"""仅测试使用。macOS OS sandbox 验证通过前，禁止启动任何 Agent（包括 --version）。

Python 控制器不读取用户配置；子进程只读系统/显式安装目录与临时配置，
只能连接本次 mock 端口，不能通过 Mach 服务访问 Keychain/网络代理。
无沙箱的平台明确不支持，不退回仅靠 HOME 环境变量的伪隔离。

交互与证据基座（仅本文件与 native_headless.mjs 使用，不进应用 IPC/日志/审计）：
- TuiSession：有界文本输入 + 结构化按键 + 逐步等待新帧 + 幂等回收；
- render_frame：把 PTY 字节渲染成文本帧与单元格样式（焦点判定用）；
- capture_default：在全新默认状态实例上采集基线；
- field_evidence：字段证据报告骨架，任何情况下都不声明字段已生效。
"""
import argparse
import atexit
import base64
import contextlib
import errno
import fcntl
import hashlib
import http.server
import importlib.util
import json
import os
from pathlib import Path
import pty
import re
import select
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import weakref
import termios
import threading
import time

# 策略 / 探针 / 安装根解析的**单一实现源**(Task 3):seatbelt_policy 与桌面
# PTY 沙箱闸(isolated_pty_sandbox.rs)共用,本文件不再保留本地实现。
# live.rs 的 python_script 用 `-I` 隔离模式运行(脚本目录不进 sys.path),
# 按文件位置加载;直跑 / unittest 走正常 import。
try:
    from seatbelt_policy import (PROBE_SOURCE, compile_probe, installed_commands,
                                 sandbox_profile, verify)
except ImportError:
    _policy_spec = importlib.util.spec_from_file_location(
        "seatbelt_policy", Path(__file__).resolve().with_name("seatbelt_policy.py"))
    seatbelt_policy = importlib.util.module_from_spec(_policy_spec)
    _policy_spec.loader.exec_module(seatbelt_policy)
    PROBE_SOURCE = seatbelt_policy.PROBE_SOURCE
    compile_probe = seatbelt_policy.compile_probe
    installed_commands = seatbelt_policy.installed_commands
    sandbox_profile = seatbelt_policy.sandbox_profile
    verify = seatbelt_policy.verify


def isolated_env(home, temp, port):
    home, temp = Path(home), Path(temp)
    env = {
        "HOME": str(home), "TMPDIR": str(temp), "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
        "TERM": "xterm-256color", "LANG": "en_US.UTF-8", "COLORFGBG": "15;0",
        "XDG_CONFIG_HOME": str(home / ".config"), "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_CACHE_HOME": str(home / ".cache"), "XDG_STATE_HOME": str(home / ".local/state"),
        "CLAUDE_CONFIG_DIR": str(home / ".claude"), "KIMI_HOME": str(home / ".kimi"),
        "KIMI_CODE_HOME": str(home / ".kimi-code"), "CODEX_HOME": str(home / ".codex"),
        "DISABLE_AUTOUPDATER": "1", "DISABLE_UPDATES": "1", "DISABLE_TELEMETRY": "1",
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1", "DISABLE_ERROR_REPORTING": "1",
        "KIMI_CODE_NO_AUTO_UPDATE": "1", "KIMI_CLI_NO_AUTO_UPDATE": "1",
        "OPENCODE_DISABLE_AUTOUPDATE": "1", "DO_NOT_TRACK": "1",
        "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null",
        "PYTHONNOUSERSITE": "1", "PYTHONDONTWRITEBYTECODE": "1",
    }
    for vendor in ["ANTHROPIC", "OPENAI", "KIMI"]:
        env[vendor + "_API_KEY"] = "sk-kaya-isolated-fake-never-valid"
        env[vendor + "_BASE_URL"] = f"http://127.0.0.1:{port}"
    return env


def _rglob_tolerant(root):
    """`Path(root).rglob("*")`，但容忍条目在扫描期间消失。

    活的 CLI 会在我们扫描时**建 / 删**自己的锁文件(实测 Kimi Code 的
    `.kimi-code/.projects-write-lock.lock`)—— 目录项在 scandir 与 stat
    之间消失会让 `rglob` 直接抛 FileNotFoundError,整轮真机验收崩掉。

    这里逐层 scandir:扫不到 / 读不到的目录**跳过**,其余与 `rglob` 同
    语义(遇到 symlink 只记录、**不**下钻 —— 绝不跟随到任何用户文件)。
    """
    pending = [Path(root)]
    while pending:
        current = pending.pop()
        try:
            with os.scandir(current) as scan:
                entries = list(scan)
        except OSError:
            continue
        for entry in entries:
            path = Path(entry.path)
            yield path
            try:
                if entry.is_dir() and not entry.is_symlink():
                    pending.append(path)
            except OSError:
                continue


def manifest(home):
    # 只遍历自建临时HOME。拒绝symlink，不跟随到任何用户文件。
    result = {}
    for path in _rglob_tolerant(home):
        try:
            if path.is_symlink():
                result[str(path.relative_to(home))] = "symlink-not-followed"
            elif path.is_file():
                result[str(path.relative_to(home))] = hashlib.sha256(path.read_bytes()).hexdigest()
        except OSError:
            # 条目在扫描期间消失(活 CLI 的锁文件)—— 跳过它。清单是**尽力
            # 而为**的快照:少一条只可能让「前后差异」更保守(多一条「消
            # 失 / 新增」),不可能把没采到的改动漏判成「无变化」。
            continue
    return result


@contextlib.contextmanager
def child_process(command, **kwargs):
    proc = subprocess.Popen(command, start_new_session=True, **kwargs)
    try:
        yield proc
    finally:
        # 包括断言/超时/正常退出；组内后代也收尾，始终wait直接子进程。
        reap_group(proc)


def reap_group(proc):
    """杀掉整个进程组并回收直接子进程；异常路径与正常退出共用同一条收尾路径。"""
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    except PermissionError:
        # macOS：组长已退出未回收（僵尸）时 killpg 报 EPERM，组内已无存活成员。
        # 用 0 号信号确认后忽略；仍有存活成员则不掩盖失败。
        try:
            os.killpg(proc.pid, 0)
        except (ProcessLookupError, PermissionError):
            pass
        else:
            proc.wait()
            raise
    proc.wait()


# ── 交互与样式帧基座（仅测试进程内使用） ────────────────────────────────

RENDERER = Path(__file__).resolve().with_name("native_headless.mjs")
REPO_ROOT = Path(__file__).resolve().parents[3]
HEADLESS_BUNDLE = REPO_ROOT / "node_modules/@xterm/headless/lib-headless/xterm-headless.mjs"

# 结构化按键闭集：前端不发送任意按键，后端只按这张表编码。
KEY_SEQUENCES = {
    "enter": b"\r",
    "escape": b"\x1b",
    "up": b"\x1b[A",
    "down": b"\x1b[B",
    "right": b"\x1b[C",
    "left": b"\x1b[D",
    "tab": b"\t",
    "backtab": b"\x1b[Z",
    # Alt+S = Kimi picker 的「仅当前会话」提交键（与 Rust
    # `encode_runtime_key(RuntimeKey::Alt('s'))` 同款字节）。
    "alt+s": b"\x1bs",
    "ctrl+t": b"\x14",
}

# 有界文本输入上限，防止把整段正文塞进一次写。
TEXT_LIMIT = 4096

# PTY 输出上限：只保留最近这么多字节（tail 窗口）。超出即丢最旧的一段并标
# truncated —— 报告口径的 output 与交给渲染器的 payload 共用这一个上限，
# 长会话不会退化成 O(n²)。
MAX_PTY_BYTES = 65536

# ── 本进程拥有的临时目录:所有权 + 有界回收 ──────────────────────────
#
# 历史问题:隔离验收的沙箱根目录用 `tempfile.mkdtemp(prefix="kaya-native-…")`
# 建出来后**从不回收** —— 一次 live 跑批留下约 100 个目录(单次约 300MB),
# 跑几轮就把机器磁盘写满(2026-11-06 实测:`OSError: [Errno 28] No space
# left on device`)。
#
# 现在的口径:
# - **所有权**:本进程建的每个临时根都登记进 `_OWNED_ROOTS`,并写一个归属
#   标记文件(内容 = 本进程 pid);
# - **回收**:正常路径靠 `Sandbox` 的终结器(对象离开作用域即释放),异常
#   路径由 `atexit` 兜底;两条路都只删「登记过 **且** 标记里的 pid 就是
#   本进程」的目录 —— **别的进程 / 别的批次**留下的目录绝不会被误删;
# - `TemporaryDirectory` 上下文(自带清理)继续用于不再需要的短命目录。
_OWNED_ROOTS = set()
_OWNER_MARKER = ".kaya-native-owner"


def _owner_marker(root):
    return Path(root) / _OWNER_MARKER


def owned_tempdir(prefix):
    """建一个**本进程拥有**的临时目录，并登记到回收表。"""
    root = tempfile.mkdtemp(prefix=prefix)
    resolved = str(Path(root).resolve())
    try:
        _owner_marker(resolved).write_text(str(os.getpid()))
    except OSError:
        pass
    _OWNED_ROOTS.add(resolved)
    return root


def release_tempdir(root):
    """释放一个 owned 临时根（幂等）。

    只删「本进程登记过 **且** 标记文件里的 pid == 本进程」的目录 ——
    非本进程 / 非本次运行的目录一律不碰。返回是否真的删掉了。
    """
    if not root:
        return False
    path = str(root)
    try:
        marker = _owner_marker(path)
        owned = marker.is_file() and marker.read_text().strip() == str(os.getpid())
    except OSError:
        owned = False
    if not owned:
        # 不是本进程拥有的目录 —— 绝不误删（别的进程 / 别的批次）。
        _OWNED_ROOTS.discard(path)
        return False
    shutil.rmtree(path, ignore_errors=True)
    _OWNED_ROOTS.discard(path)
    return True


def reclaim_owned_tempdirs():
    """回收本进程登记过的**全部**目录（atexit / 异常路径兜底）。"""
    for root in list(_OWNED_ROOTS):
        release_tempdir(root)


atexit.register(reclaim_owned_tempdirs)

# 每个 CLI 的**额外启动参数**（只在隔离环境里用；不改用户配置、不改行为
# 语义之外的任何东西）。
#
# codex 0.166.0 的 `--no-daemon`：默认会拉起「pid 托管的 app server」并用
# `ps` 记录它的 pid；OS sandbox 默认禁掉 `process-info*`（`ps` 需要）→
# `ps` 报 EPERM → codex 直接退出。codex 自己给出的绕行方式就是它（错误
# 信息里原文：`To work without the background server, rerun the same command
# with --no-daemon`）。
AGENT_EXTRA_ARGS = {
    "codex": ["--no-daemon"],
}

# 测试自有会话的最小环境：绝不继承真实 HOME / 凭据 / 代理 / NODE_OPTIONS。
MINIMAL_ENV = {
    "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
    "TERM": "xterm-256color",
    "LANG": "en_US.UTF-8",
}


class RendererUnavailable(RuntimeError):
    """渲染依赖缺失（node 或 @xterm/headless 未安装）。"""


def renderer_available():
    """渲染器可用性：需要 node 与仓库已声明的 @xterm/headless。"""
    if not shutil.which("node"):
        return False
    return HEADLESS_BUNDLE.is_file()


def _renderer_env():
    # 清空环境：只留 PATH，避免 NODE_OPTIONS / 代理 / 凭据进入渲染进程。
    return {"PATH": os.environ.get("PATH", "/usr/bin:/bin")}


def _coalesce_styles(entries):
    """把逐格样式合并成同行同背景的连续区间。"""
    merged = []
    for entry in sorted(entries, key=lambda item: (item["row"], item["start"])):
        if merged:
            last = merged[-1]
            if last["row"] == entry["row"] and last["bg"] == entry["bg"] and last["end"] == entry["start"]:
                last["end"] = entry["end"]
                last["text"] += entry.get("text", "")
                continue
        merged.append({"row": entry["row"], "start": entry["start"], "end": entry["end"],
                       "text": entry.get("text", ""), "bg": entry["bg"]})
    return merged


class Frame:
    """一帧终端画面。raw 与 text 只留在测试进程内存里，不进任何报告。"""

    def __init__(self, text, styles, raw, truncated=False):
        self.text = text
        self.styles = styles
        self.raw = raw
        # 渲染输入是否被 tail 窗口截断；截断帧不代表完整屏幕。
        self.truncated = truncated

    def evidence_styles(self):
        """报告口径的样式：只要行、列区间和背景色，不带单元格文本。"""
        return [{"row": item["row"], "start": item["start"], "end": item["end"], "bg": item["bg"]}
                for item in self.styles]


def frame_summary(frame):
    """报告口径的画面摘要：行数、样式区间与截断后的文本；原始字节不进报告。"""
    return {"lines": len(frame.text.splitlines()), "styles": frame.evidence_styles(),
            "text": frame.text[:4096], "truncated": frame.truncated}


def config_diff(before, after):
    """只比较临时 HOME 内配置文件的哈希差异；不复制任何文件正文。"""
    paths = sorted(set(before) | set(after))
    return [{"path": path, "before": before.get(path), "after": after.get(path)}
            for path in paths if before.get(path) != after.get(path)]


def version_fingerprint(capture):
    """CLI 版本与启动结局的指纹：退出码 + 首行输出。忽略崩溃转储里的随机临时路径。"""
    output = (capture.get("output") or "").strip()
    first_line = output.splitlines()[0].strip() if output else ""
    return {"exit": capture.get("exit"), "first_line": first_line}


# ── Kimi 字段验收（2026-11-06，隔离环境 Kimi Code 2.5.0） ──
#
# 真机帧契约（隔离会话抓取）：
# - `/permission` picker：标题 `Select permission mode`，页脚
#   `↑↓ navigate · Enter select · Esc cancel`，三行选项
#   `Always Ask` / `Ask When Needed` / `Never Ask`（每行下面各带一句说明），
#   焦点行行首 `❯`，当前档位行带 `← current`；
# - `/effort` picker：标题 `Select thinking effort`，页脚
#   `←→ switch · Enter select · Alt+S session-only · Esc cancel`，档位在
#   **同一行**（`Off Minimal Low Medium [ High ] Xhigh Max`），当前档位带方括号；
# - 状态栏：`[ <mode badge>  ]<model>[ thinking: <level>]  <cwd>  <tip>`；
#   `Ask When Needed` / `Never Ask` / `plan` 是 badge，**Always Ask 没有
#   badge**（manual 模式不渲染模式词）；`thinking:` 段**只在模型声明了
#   思考能力时才渲染**（实测：mock 模型不声明 → 无该段；声明
#   `capabilities = ["tool_use","thinking"]` → 渲染 `thinking: high`）；
# - `/permission` 的页脚**没有** `Alt+S session-only` —— 只有 `Enter select`；
#   `/effort` 的页脚**有** `Alt+S session-only` —— 提交键是 Alt+S。
KIMI_PERMISSION_TITLE = "Select permission mode"
KIMI_EFFORT_TITLE = "Select thinking effort"
KIMI_PERMISSION_OPTIONS = ("Always Ask", "Ask When Needed", "Never Ask")
# 内部目标值 → picker 行标签。
KIMI_PERMISSION_TARGETS = (
    ("manual", "Always Ask"),
    ("ask when needed", "Ask When Needed"),
    ("never ask", "Never Ask"),
)
# 内部目标值 → `/effort` 档位（真机实测默认档是 `high`）。
KIMI_EFFORT_TARGETS = (
    ("minimal", "Minimal"),
    ("low", "Low"),
    ("medium", "Medium"),
    ("xhigh", "Xhigh"),
    ("max", "Max"),
)
# 状态栏 footer：`[ badge  ]model[ thinking: level]  cwd…`。cwd 槽以 `…/`
# （窄终端截断）或 `/` 开头 —— 它把「模型槽」和普通行文区分开。
_KIMI_FOOTER = re.compile(
    r"^[ \t]*(?:(?P<badge>Ask When Needed|Never Ask|plan)[ \t]{2,})?"
    r"(?P<model>[^\s]+)(?:[ \t]+thinking:[ \t]*(?P<thinking>[A-Za-z0-9_]+))?"
    r"[ \t]{2,}(?:…/|/)"
)
# 配置里出现这些键 = 写了**全局默认**（Kimi 的默认权限模式键）。
_KIMI_PERMISSION_DEFAULT_KEYS = ("default_permission_mode", "defaultPermissionMode",
                                 "permission_mode")
# 配置里出现这些键 = 写了**全局默认**的思考档位。
_KIMI_EFFORT_DEFAULT_KEYS = ("default_effort", "defaultEffort")
# A/B 都稳定之后的 HOME 基线 → 操作后的差异**只允许**落在这张精确、
# 最小的白名单里（会话期持续追加的日志 / 遥测记录 / 本地缓存 /
# 历史索引）。这些都不是「配置」—— 任何别的路径变化（尤其是
# permission / default 相关）都不得判 proven。
KIMI_CONFIG_ALLOWLIST = (
    ".kimi-code/logs/",
    ".kimi-code/telemetry/",
    ".kimi-code/cache/",
    ".kimi-code/sessions/.index-cache/",
    ".kimi-code/user-history/",
)
# 原子写的临时文件:CLI 用「写临时文件 + rename」落盘,临时文件只存在
# 毫秒级,但清单仍会把它记成一次变化。只允许**已知易变目标**的临时
# 文件 —— `config.toml.tmp.*` 不在白名单里(那说明全局默认被写了)。
KIMI_CONFIG_ALLOWLIST_FILES = (
    ".kimi-code/projects.json.tmp.",
    ".kimi-code/.projects-write-lock.tmp.",
)
# 这些文件在会话期**只**刷新易变字段（时间戳）—— 归一化后再比哈希,
# 免得把时间戳 churn 误判成「配置被改」。
KIMI_VOLATILE_PROJECT_REGISTRY = ".kimi-code/projects.json"


def kimi_stable_manifest(home):
    """Kimi 专用清单:把「只刷新时间戳」的文件归一化后再算哈希。

    实测(2026-11-06):`projects.json` 的唯一差异是每个项目的
    `last_opened_at`(会话打开项目时刷新)—— 除此之外逐字相同。
    """
    result = manifest(home)
    relative = KIMI_VOLATILE_PROJECT_REGISTRY
    if relative not in result:
        return result
    try:
        payload = json.loads((Path(home) / relative).read_text())
    except (OSError, ValueError):
        return result
    for entry in payload.get("projects", {}).values():
        if isinstance(entry, dict):
            entry.pop("last_opened_at", None)
    result[relative] = hashlib.sha256(
        json.dumps(payload, sort_keys=True, ensure_ascii=False).encode("utf-8")).hexdigest()
    return result


def kimi_footer(text):
    """状态栏 footer 行的匹配结果（None = 状态栏不在屏上）。"""
    for line in text.splitlines():
        matched = _KIMI_FOOTER.match(line)
        if matched:
            return matched
    return None


def kimi_permission_status(text):
    """状态栏的 Permission 段（与 Rust 目录解析同口径）。

    `Ask When Needed` / `Never Ask` / `plan` 是显式 badge；**Always Ask 没有
    badge** —— 只有在模型槽确实在屏上时才是 `manual`（与 Rust 侧「badge 不
    命中但模型命中 → 兜底 manual」一致）。
    """
    matched = kimi_footer(text)
    if matched is None:
        return None
    badge = matched.group("badge")
    if badge == "Ask When Needed":
        return "ask when needed"
    if badge == "Never Ask":
        return "never ask"
    if badge == "plan":
        return "plan"
    return "manual"


def kimi_thinking_status(text):
    """状态栏的思考档位段（**只在模型声明了思考能力时才有**）。"""
    matched = kimi_footer(text)
    if matched is None:
        return None
    thinking = matched.group("thinking")
    return thinking.lower() if thinking else None


def kimi_focused_option(text):
    """picker 里当前聚焦的选项下标（None = 没找到焦点行）。"""
    for line in text.splitlines():
        if "❯" not in line:
            continue
        for index, label in enumerate(KIMI_PERMISSION_OPTIONS):
            if label in line:
                return index
    return None


def kimi_effort_row(text):
    """`/effort` picker 的档位行:(当前档位, 档位顺序)。

    真机形态(2.5.0):一行七个档位,当前档位带方括号
    (`Off      Minimal      Low      Medium    [ High ]    Xhigh      Max`)。
    方括号标的是**光标位置**;picker 打开时光标落在**当前会话档位**上 ——
    这正是「重开 picker 读当前档位」能当生效证据的原因。
    """
    for line in text.splitlines():
        if "[" not in line or "]" not in line:
            continue
        found = re.search(r"\[\s*([^\]]+?)\s*\]", line)
        if not found:
            continue
        order = [token.lower() for token in re.findall(r"[A-Za-z]+", line)]
        current = found.group(1).strip().lower()
        if current and len(order) > 1:
            return current, order
    return None, []


def kimi_observation(session, status_of):
    """一次字段观测。

    **观测不到就是未知(None)**:进程已退出 / 帧被截断 / 状态段读不到,
    一律不算「未变化」—— 拿不到证据就没有结论。
    """
    if session.proc.poll() is not None:
        return None
    try:
        frame = session.current_frame()
    except Exception:
        return None
    if frame.truncated:
        return None
    return status_of(frame.text)


def kimi_config_allowlist_violations(diff):
    """配置差异里**不允许**出现的路径(白名单之外的一切)。

    白名单只放两类:会话期持续追加的日志 / 缓存目录,以及已知易变目标的
    原子写临时文件。`config.toml` 与任何默认值相关的路径都**不在**其中
    —— 一旦出现就是「未声明变化」,不得判 proven。
    """
    violations = []
    for entry in diff:
        path = entry["path"]
        if any(path.startswith(prefix) for prefix in KIMI_CONFIG_ALLOWLIST):
            continue
        if any(path.startswith(prefix) for prefix in KIMI_CONFIG_ALLOWLIST_FILES):
            continue
        violations.append(path)
    return violations


def kimi_default_writes(home):
    """临时 HOME 里有没有**全局默认**写入(权限 / 思考档位)。"""
    base = Path(home) / ".kimi-code"
    hits = []
    if not base.exists():
        return hits
    for path in sorted(base.rglob("*")):
        if not path.is_file():
            continue
        try:
            content = path.read_text(errors="replace")
        except OSError:
            continue
        if any(key in content for key in _KIMI_PERMISSION_DEFAULT_KEYS + _KIMI_EFFORT_DEFAULT_KEYS):
            hits.append(str(path.relative_to(home)))
    return hits


# ── Codex 字段验收（2026-11-06，隔离环境 codex-cli 0.166.0） ──
#
# 真机帧契约（隔离会话抓取）：
# - `/status` 输出块：回显行是**逐字的** `/status`，块内是
#   `Model:  <显示锚点> (reasoning <档>, summaries auto)` 与
#   `Model provider:  <provider>`；
# - `/model <别名>` 直参：转写 `• Model changed to <别名> <档> for this session
#   only`（**当前会话**语义由 codex 自己写出来）；
# - `/model` picker：标题 `Select Model and Effort`，页脚 `enter select · esc
#   back`，当前行带 `(current)`，焦点标记 `›`（composer 提示符也是 `›`）。
CODEX_STATUS_ECHO = "/status"
CODEX_MODEL_CHANGED_MARK = "Model changed to"
CODEX_SESSION_ONLY_MARK = "for this session only"
# 「仅当前会话」转写的后缀（codex 自己写的）。
CODEX_SESSION_ONLY_SUFFIX = CODEX_SESSION_ONLY_MARK
# `/model` picker 的原生标题 / 页脚 / 当前标记(实测 codex-cli 0.166.0)。
CODEX_MODEL_PICKER_TITLE = "Select Model and Effort"
CODEX_MODEL_PICKER_FOOTER = "enter select · esc back"
CODEX_MODEL_CURRENT_MARKER = "(current)"
# `/permissions` picker 的原生标题 / 页脚 / 当前标记(实测 codex-cli 0.166.0)。
#
# 实测帧:
#
# ```
#   Update Model Permissions
#
# › 1. Ask for approval  Read and edit workspace files and run commands, with approval required for internet access or edits outside the workspace
#   2. Approve for me    Only ask for actions detected as potentially unsafe
#   3. Full Access       Use with caution: Codex can edit files outside this workspace and access the internet without approval
#   4. Read Only         Read workspace files, with approval required for edits or internet access
#
#   enter select · esc back
# ```
#
# 焦点标记是 `›`(U+203A)—— **与 composer 提示符同形**,所以它只能用来在
# 已识别的 picker 区域里定位焦点行,不能当「弹层还开着」的闭合证据。
CODEX_PERMISSION_PICKER_TITLE = "Update Model Permissions"
CODEX_PERMISSION_PICKER_FOOTER = "enter select · esc back"
CODEX_PERMISSION_CURRENT_MARKER = "(current)"
CODEX_PERMISSION_DISABLED_MARKER = "(disabled"
# codex 的行首焦点标记(实测 `›`;`❯`/`▸` 是二进制静态推断的形态)。
CODEX_FOCUS_MARKERS = ("›", "❯", "▸")
# 内部 Permission 值 → (picker 行标签, 新鲜 `/status` 的权限值)。
#
# 映射取自**上游 codex 源码**(openai/codex
# `codex-rs/utils/approval-presets/src/lib.rs` +
# `codex-rs/tui/src/chatwidget/permissions_menu.rs`):picker 行与
# **approval preset id** 一一对应,上游的渲染规则是
#
# ```text
# match (preset.id, approvals_reviewer) {
#     ("auto", ApprovalsReviewer::AutoReview) => "Approve for me",
#     ("auto", ApprovalsReviewer::User)      => "Ask for approval",
#     _                                       => preset.label,   // "Read Only" / "Full Access"
# }
# ```
#
# ⇒ 内部 `auto` ≡ preset `auto`(reviewer=user)≡ `Ask for approval`;
# 内部 `read only` ≡ preset `read-only` ≡ `Read Only`。
#
# `/status` 的权限段形态是 `<profile 展示名> (<审批策略展示名>)`(实测)。
CODEX_PERMISSION_PRESETS = (
    ("auto", "Ask for approval", "Workspace (Ask for approval)"),
    ("read only", "Read Only", "Read Only (Ask for approval)"),
)
# Codex 的模型目录条目：(网关别名, 显示锚点, 优先级, 思考档位, 默认档位)。
#
# 显示锚点 = 「provider 名 (模型 id)」这一整行 —— 生产侧 codex 的
# `display_name` 就是它（`build_codex_model_catalog` 覆写身份字段），所以
# `/status` 的 `Model:` 行与 picker 行都渲染它。
CODEX_MODEL_CATALOG = (
    ("kaya/live-a", "isolated mock (live-a)", 0,
     ["low", "medium", "high", "xhigh"], "medium"),
    ("kaya/live-b", "isolated mock (live-b)", 1,
     ["low", "medium", "high", "xhigh"], "medium"),
)
CODEX_MODEL_TARGET = "kaya/live-b"
CODEX_MODEL_DEFAULT = "kaya/live-a"
# 别名 → 显示锚点(与 CODEX_MODEL_CATALOG 同源)。
CODEX_MODEL_ANCHORS = {alias: anchor for alias, anchor, _, _, _ in CODEX_MODEL_CATALOG}
# A/B 都稳定之后的 HOME 基线 → 操作后的差异**只允许**落在这张白名单里。
# 全是**会话期运行态**（状态库 / 日志库 / 会话文件 / 快照 / 锁 / 临时目录），
# 都不是「配置」；`config.toml` 与任何默认值相关的路径都**不在**其中 ——
# 一旦出现就是「未声明变化」，不得判 proven。
CODEX_CONFIG_ALLOWLIST = (
    ".codex/state_5.sqlite",
    ".codex/logs_2.sqlite",
    ".codex/goals_1.sqlite",
    ".codex/memories_1.sqlite",
    ".codex/queue_1.sqlite",
    ".codex/thread_history_1.sqlite",
    ".codex/sessions/",
    ".codex/archived_sessions/",
    ".codex/shell_snapshots/",
    ".codex/thread-writer-locks/",
    ".codex/tui-thread-reference-capabilities/",
    ".codex/tmp/",
    ".codex/.tmp/",
    ".codex/log/",
)
# donor 缓存：同一个 codex 命令只取一次内置目录。
_CODEX_CATALOG_DONORS = {}
# 配置里出现这些键 = 写了**全局默认模型 / 默认档位**。
#
# `model_reasoning_effort` / `plan_mode_reasoning_effort` 是 codex 的
# **全局默认档位**键 —— 思考强度必须是**会话级**的,写这两个键就是
# session-only 违规(与默认模型写入同等对待)。
_CODEX_MODEL_DEFAULT_KEYS = (
    "model =",
    "default_model",
    "defaultModel",
    "model_reasoning_effort",
    "plan_mode_reasoning_effort",
)
# 配置里出现这些键 = 写了**全局默认权限 / 审批策略**。
#
# Permission 必须是**会话级**的:写这些键就是把当前会话的选择落成了全局
# 默认(与默认模型写入同等对待)。
_CODEX_PERMISSION_DEFAULT_KEYS = (
    "approval_policy",
    "approvals_reviewer",
    "sandbox_mode",
    "permission_profile",
    "default_permissions",
)


def codex_catalog_donor(sandbox, command):
    """从隔离环境里的 `codex debug models` 取一个可克隆的 donor 条目。

    donor 必须带 `base_instructions` —— 少了它 codex 整份 catalog 解析失败
    （实测 0.166.0：`missing field 'shell_type'` / 解析错误直接让 TUI 起不来）。
    """
    key = tuple(map(str, command))
    if key in _CODEX_CATALOG_DONORS:
        return _CODEX_CATALOG_DONORS[key]
    capture = sandbox.capture([*command, "debug", "models"], timeout=90, max_output=8 * 1024 * 1024)
    output = capture.get("output") or ""
    payload = None
    start = output.find("{")
    while start >= 0 and payload is None:
        try:
            payload = json.JSONDecoder().raw_decode(output[start:])[0]
        except ValueError:
            start = output.find("{", start + 1)
    if not isinstance(payload, dict):
        raise RuntimeError("codex debug models produced no JSON catalog")
    models = payload.get("models") or []
    donor = next((m for m in models
                  if m.get("slug") == "gpt-5.5" and m.get("base_instructions")), None)
    if donor is None:
        donor = next((m for m in models if m.get("base_instructions")), None)
    if donor is None:
        raise RuntimeError("codex bundled catalog has no donor entry")
    _CODEX_CATALOG_DONORS[key] = donor
    return donor


def codex_catalog_entry(donor, alias, anchor, priority, efforts, default_effort):
    """按模型行投影身份与 reasoning 档位；donor 只补同档位的描述。"""
    entry = json.loads(json.dumps(donor))
    donor_levels = donor.get("supported_reasoning_levels") or []
    levels = []
    for effort in efforts:
        preset = next((level for level in donor_levels
                       if isinstance(level, dict) and level.get("effort") == effort), None)
        levels.append(json.loads(json.dumps(preset)) if preset is not None
                      else {"effort": effort, "description": effort})
    entry.update({
        "slug": alias,
        "display_name": anchor,
        "description": f"{anchor} (via Kaya)",
        "priority": priority,
        "context_window": 32768,
        "max_context_window": 32768,
        "additional_speed_tiers": [],
        "service_tiers": [],
        "availability_nux": None,
        "upgrade": None,
        "input_modalities": ["text"],
        "supported_reasoning_levels": levels,
        "default_reasoning_level": default_effort if default_effort in efforts else None,
    })
    return entry


def _strip_reasoning_suffix(value):
    """剥掉 `/status` 的 `Model:` 值尾部的 `(reasoning …, summaries …)`。

    **只认 `(reasoning ` 开头的那一段**：完整行锚点本身可能以 `)` 结尾
    （例如 `provider 名 (模型 id)`），无脑剥最后一对括号会把锚点削掉。
    """
    trimmed = value.strip()
    if not trimmed.endswith(")"):
        return trimmed
    index = trimmed.find("(reasoning ")
    if index < 0:
        return trimmed
    return trimmed[:index].strip()


def _reasoning_level(value):
    """`Model:` 值尾部 `(reasoning <档位>, summaries …)` 里的档位。

    **只认 `(reasoning ` 开头的那一段**（锚点本身可能以 `)` 结尾）。
    该版本不展示 reasoning → None。
    """
    trimmed = value.strip()
    index = trimmed.find("(reasoning ")
    if index < 0:
        return None
    rest = trimmed[index + len("(reasoning "):]
    end = rest.find(",")
    if end < 0:
        end = rest.find(")")
    if end < 0:
        return None
    level = rest[:end].strip()
    return level or None


def codex_status_entries(text):
    """`/status` 输出块的 **(模型锚点, reasoning 档位)** 列表（按出现顺序）。

    每块以**逐字的 `/status` 回显行**开头 —— composer 里的 `› /status`
    （输入回显）与斜杠菜单行都不算。块内取 `Model:` 行：值是目录里的完整
    行锚点，尾部跟 `(reasoning <档位>, summaries …)`。
    """
    entries = []
    current = None
    for line in text.splitlines():
        stripped = line.strip()
        if stripped == CODEX_STATUS_ECHO:
            if current is not None:
                entries.append(current)
            current = None
            continue
        if stripped.startswith("Model provider:"):
            continue
        if stripped.startswith("Model:") and current is None:
            raw = stripped[len("Model:"):]
            current = (_strip_reasoning_suffix(raw), _reasoning_level(raw))
    if current is not None:
        entries.append(current)
    return entries


def codex_status_blocks(text):
    """`/status` 输出块的模型值列表（按出现顺序）。"""
    return [model for model, _ in codex_status_entries(text)]


def codex_model_alias(anchor):
    """显示锚点 → 网关别名（None = 不是本 fixture 里的模型）。"""
    for alias, value, _, _, _ in CODEX_MODEL_CATALOG:
        if value == anchor:
            return alias
    return None


def codex_model_observation(session):
    """一次模型观测（None = 观测不到 = 未知）。

    观测不到（进程退出 / 帧被截断 / 状态块读不到）一律不算「未变化」。
    """
    if session.proc.poll() is not None:
        return None
    try:
        frame = session.current_frame()
    except Exception:
        return None
    if frame.truncated:
        return None
    blocks = codex_status_blocks(frame.text)
    if not blocks:
        return None
    return codex_model_alias(blocks[-1])


def _session_alive(session):
    """实例还活着吗（PTY 已关 → 写键会 EIO）。"""
    if session.proc.poll() is not None:
        return False
    try:
        session.current_frame()
    except Exception:
        return False
    return True


def codex_read_status(session, timeout=60):
    """发 `/status` 并等一块**新的**状态块，返回 (模型锚点, 档位)。

    「新」= 状态块数量比发命令前多 —— 屏上只有变更前那一块时读到的是
    **陈旧**证据，不得当现状。观测不到 → None（未知，不是「未变」）。

    实例中途退出（PTY 关闭 → 写键 EIO）同样记「未知」：观测不到就没有
    结论，绝不折成「未变化」。

    **截止时间给得宽**（默认 60s）：真机套件常与其它负载同机跑，codex
    的首屏 / 状态块渲染会明显变慢 —— 超时只说明「这一刻没看到」，不
    说明「没生效」。
    """
    try:
        before = len(codex_status_entries(session.current_frame().text))
    except Exception:
        before = 0
    try:
        session.send_text(CODEX_STATUS_ECHO)
        session.pump(0.8)
        session.send_key("enter")
    except (OSError, ValueError):
        return None
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        frame = session.read_frame(timeout=1.5)
        if frame.truncated:
            return None
        entries = codex_status_entries(frame.text)
        if len(entries) > before:
            return entries[-1]
    return None


def codex_read_model(session, timeout=60):
    """发 `/status` 并等一块**新的**状态块，返回模型别名（None = 未知）。

    截止时间与思考强度口径一致（60s）：真机套件常与其它负载同机跑，
    状态块渲染会明显变慢 —— 超时只说明「这一刻没看到」。
    """
    entry = codex_read_status(session, timeout)
    if entry is None:
        return None
    return codex_model_alias(entry[0])


def codex_observation(session, timeout=60, attempts=3):
    """一次观测：`{"model": 别名, "reasoning": 档位}`（None = 观测不到）。

    观测不到（进程退出 / 帧被截断 / 状态块读不到）一律记「未知」——
    绝不折成「未变化」。

    **重试**：真机套件常与其它负载同机跑，codex 在负载下渲染状态块会
    明显变慢；一次读不到就再读一次（每次 `/status` 都会追加新块，所以
    重试读到的仍是**新鲜**块）。重试用尽仍读不到 → 「未知」。
    """
    for _ in range(max(1, attempts)):
        if not _session_alive(session):
            return None
        entry = codex_read_status(session, timeout)
        if entry is not None:
            anchor, reasoning = entry
            return {"model": codex_model_alias(anchor), "reasoning": reasoning}
    return None


def codex_apply_model(session, alias):
    """在当前实例上执行 `/model <别名>`（当前会话直参），返回 (转写, error)。

    转写里必须出现 codex 自己写的 `for this session only` —— 这是
    session-only 语义的**直接**证据。
    """
    session.send_text(f"/model {alias}")
    session.pump(0.8)
    session.send_key("enter")
    deadline = time.monotonic() + 25
    while time.monotonic() < deadline:
        frame = session.read_frame(timeout=1.5)
        for line in frame.text.splitlines():
            if CODEX_MODEL_CHANGED_MARK in line and alias in line:
                return line.strip(), None
    return None, "model_change_not_observed"


def codex_effort_notice_level(line):
    """从转写行里取 effort 档位（None = 不是档位转写）。

    实测形态：`• Model changed to kaya/live-a high for this session only`
    —— 档位是 `for this session only` 之前的**最后一个 token**。

    **逐字比对**：`xhigh` 里**不含** `high` —— 用子串判定会把上一次
    `xhigh` 的转写读成这次 `high` 的转写。
    """
    if CODEX_MODEL_CHANGED_MARK not in line:
        return None
    index = line.find(CODEX_SESSION_ONLY_SUFFIX)
    if index < 0:
        return None
    tokens = line[:index].strip().split()
    return tokens[-1] if tokens else None


def codex_apply_effort(session, target):
    """在当前实例上执行 `/model --reasoning=<档位>`（当前会话直参）。

    返回 (转写, error)。转写里必须出现 codex 自己写的
    `for this session only` —— 这是 session-only 语义的**直接**证据。

    **新鲜性**：转写条数必须**增加**（屏上留着上一次同档位的转写时不算
    本次的）。实测 codex 在「档位本来就是当前值」时**也**写这条转写，
    所以这一条对每个可用档位都成立。
    """
    try:
        before = len([line for line in session.current_frame().text.splitlines()
                      if codex_effort_notice_level(line) == target])
    except Exception:
        before = 0
    try:
        session.send_text(f"/model --reasoning={target}")
        session.pump(0.8)
        session.send_key("enter")
    except (OSError, ValueError):
        return None, "instance_gone"
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        frame = session.read_frame(timeout=1.5)
        matches = [line.strip() for line in frame.text.splitlines()
                   if codex_effort_notice_level(line) == target]
        if len(matches) > before:
            return matches[-1], None
    return None, "effort_change_not_observed"


def codex_picker_row(session, anchor, timeout=25):
    """打开 `/model` picker,读目标行(完整行锚点所在行)与当前标记。

    返回 (row, has_current, is_new):
    - `row`:目标行原文(None = 没开出 picker / 没找到锚点行);
    - `has_current`:该行带 `(current)`;
    - `is_new`:该行**没在**打开 picker 之前那一屏里出现过(新鲜性)。

    口径与 Rust 适配器一致:
    - 只认**最后一次**标题渲染的区域(屏上可能留着上一次的 picker 渲染);
    - 目标行 = 完整行锚点(`provider 名 (模型 id)`)所在的那一行,当前标记
      必须在**同一行**上。
    """
    try:
        baseline = session.current_frame().text
    except Exception:
        baseline = ""
    baseline_lines = {line.strip() for line in baseline.splitlines()}
    session.send_text("/model")
    session.pump(0.8)
    session.send_key("enter")
    deadline = time.monotonic() + timeout
    frame = session.current_frame()
    while time.monotonic() < deadline:
        frame = session.read_frame(timeout=1.5)
        if CODEX_MODEL_PICKER_TITLE in frame.text:
            break
    row = None
    has_current = False
    is_new = False
    lines = frame.text.splitlines()
    title = None
    for index in range(len(lines) - 1, -1, -1):
        if CODEX_MODEL_PICKER_TITLE in lines[index]:
            title = index
            break
    if title is not None:
        footer = None
        for index in range(title + 1, len(lines)):
            if CODEX_MODEL_PICKER_FOOTER in lines[index]:
                footer = index
                break
        region = lines[title + 1:footer] if footer is not None else lines[title + 1:]
        for line in region:
            if anchor in line:
                row = line.strip()
                has_current = CODEX_MODEL_CURRENT_MARKER in line
                is_new = row not in baseline_lines
                break
    with contextlib.suppress(Exception):
        session.send_key("escape")
        session.pump(1.0)
    return row, has_current, is_new


def codex_config_allowlist_violations(diff):
    """配置差异里**不允许**出现的路径（白名单之外的一切）。

    白名单只放「会话期运行态」：状态库 / 日志库 / 会话文件 / 快照 /
    锁与临时目录 —— 都不是「配置」。`config.toml` 与任何默认值相关的路径
    都**不在**其中 —— 一旦出现就是「未声明变化」，不得判 proven。
    """
    violations = []
    for entry in diff:
        path = entry["path"]
        if any(path.startswith(prefix) for prefix in CODEX_CONFIG_ALLOWLIST):
            continue
        violations.append(path)
    return violations


def codex_permission_rows(text):
    """`/permissions` picker 的行：`[(标签, 行原文, 是否焦点行)]`。

    口径与 Rust 适配器一致：
    - 只认**最后一次**标题渲染之后的区域（屏上可能留着旧渲染）；
    - 行形态 `<焦点标记><序号>. <标签><空白><说明>`；
    - 标签取**紧跟序号之后**、到第一处两个以上空白为止的那一段，
      并摘掉行尾的 `(current)` / `(disabled)` 标记。
    """
    lines = text.splitlines()
    title = None
    for index in range(len(lines) - 1, -1, -1):
        if CODEX_PERMISSION_PICKER_TITLE in lines[index]:
            title = index
            break
    if title is None:
        return []
    rows = []
    for line in lines[title + 1:]:
        if CODEX_PERMISSION_PICKER_FOOTER in line:
            break
        stripped = line.strip()
        if not stripped:
            continue
        focused = False
        for marker in CODEX_FOCUS_MARKERS:
            if stripped.startswith(marker):
                focused = True
                stripped = stripped[len(marker):].strip()
                break
        head, dot, rest = stripped.partition(".")
        if not dot or not head.strip().isdigit():
            continue
        label = rest.strip().split("  ")[0].strip()
        for suffix in ("(current)", "(disabled)"):
            if label.endswith(suffix):
                label = label[: -len(suffix)].strip()
        rows.append((label, line.strip(), focused))
    return rows


def codex_permission_target_hits(rows, label):
    """标签匹配的行下标列表。"""
    return [index for index, (row_label, _, _) in enumerate(rows)
            if row_label == label]


def codex_permission_target_index(rows, label):
    """目标行的下标（None = 没有 / 不唯一）。

    **不唯一就不认**：上游把 preset `auto` 渲染成两行（`Ask for
    approval` 与 `Approve for me`），命中两行说明我们没定位到唯一目标。
    """
    hits = codex_permission_target_hits(rows, label)
    if len(hits) == 1:
        return hits[0]
    return None


def codex_permission_focus_index(rows):
    """焦点行下标（None = 焦点不可证）。"""
    for index, (_, _, focused) in enumerate(rows):
        if focused:
            return index
    return None


def codex_permission_status_values(text):
    """`/status` 输出块里的权限值（按块顺序；块里没有该行 → None）。

    每块以**逐字的** `/status` 回显行开头 —— composer 里的 `› /status`
    （输入回显）与斜杠菜单行都不算。
    """
    values = []
    current = None
    seen = False
    for line in text.splitlines():
        stripped = line.strip()
        if stripped == CODEX_STATUS_ECHO:
            if seen:
                values.append(current)
            current = None
            seen = True
            continue
        if stripped.startswith("Permissions:"):
            current = stripped[len("Permissions:"):].strip()
    if seen:
        values.append(current)
    return values


def _last_permission_value(text):
    """最后一块 `/status` 的权限值（None = 读不到）。"""
    values = codex_permission_status_values(text)
    return values[-1] if values else None


def codex_read_permission(session, timeout=60, attempts=3):
    """发 `/status` 并等一块**新的**状态块，返回权限值（None = 未知）。

    「新」= 状态块数量增加 **或** 最后一块的权限值变了。

    后者覆盖「屏已滚满、块数不再增加」的情形：转写区高度有限，连发几次
    `/status` 后旧块会被滚出屏外，块数不再增长 —— 但**最后一块永远是最新
    渲染的那一块**，所以「最后一块的值变了」同样证明本次命令产出了新事实。

    观测不到 → None（未知，不是「未变」）。与模型 / 思考字段同一口径：真机
    套件常与其它负载同机跑，codex 在负载下渲染状态块会明显变慢 —— 超时只
    说明「这一刻没看到」。
    """
    for _ in range(max(1, attempts)):
        if not _session_alive(session):
            return None
        try:
            before_text = session.current_frame().text
        except Exception:
            before_text = ""
        before_count = len(codex_status_entries(before_text))
        before_value = _last_permission_value(before_text)
        try:
            session.send_text(CODEX_STATUS_ECHO)
            session.pump(0.8)
            session.send_key("enter")
        except (OSError, ValueError):
            return None
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            frame = session.read_frame(timeout=1.5)
            if frame.truncated:
                return None
            entries = codex_status_entries(frame.text)
            values = codex_permission_status_values(frame.text)
            value = values[-1] if values else None
            if len(entries) > before_count:
                return value
            if before_value is not None and value is not None and value != before_value:
                return value
    return None


def codex_apply_permission(session, label, timeout=60):
    """用闭集直参选择 thread-scoped Permission，等待原生命令受理。

    受理文案只证明命令被接受，不证明字段生效；后续必须另读新鲜 `/status`
    和只读 picker 当前项。旧 picker 会写全局 reviewer，且在非 Windows
    上过滤 Read Only，因此这里绝不退回 picker 提交。
    """
    commands = {
        "Ask for approval": "/permissions :workspace --reviewer=user",
        "Read Only": "/permissions :read-only",
    }
    command = commands.get(label)
    if command is None:
        return None, "target_not_found"
    acknowledgement = f"Permission selection requested: {label}"
    try:
        before = session.current_frame().text.count(acknowledgement)
        session.send_text(command)
        session.pump(0.8)
        session.send_key("enter")
    except (OSError, ValueError):
        return None, "instance_gone"
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            frame = session.read_frame(timeout=1.5)
        except (OSError, ValueError):
            return None, "instance_gone"
        if frame.text.count(acknowledgement) > before:
            return label, None
    return None, "selection_not_requested"


def codex_permission_picker_row(session, label, timeout=25):
    """重开 `/permissions` picker,读目标行与当前标记。

    返回 (row, has_current)：
    - `row`:目标行的原文(None = 没开出 picker / 没找到目标行)；
    - `has_current`:该行带 `(current)`。

    **弹层是逐行渲染的**：标题先出来、四行后出来 —— 所以「标题出现」
    **不是**「picker 已经渲染完」的证据。这里在标题出现后**继续有界读取**，
    直到目标行可解析(或期限耗尽)，与 Rust 侧 `permission_row_state` 同一
    口径。
    """
    try:
        session.send_text("/permissions")
        session.pump(0.8)
        session.send_key("enter")
    except (OSError, ValueError):
        return None, False
    deadline = time.monotonic() + timeout
    frame = session.current_frame()
    row = None
    has_current = False
    while time.monotonic() < deadline:
        frame = session.read_frame(timeout=1.5)
        rows = codex_permission_rows(frame.text)
        if not rows:
            # 标题还没出来，或四行还没渲染出来 → 再等一帧。
            continue
        for row_label, raw, _focused in rows:
            if row_label == label:
                row = raw
                has_current = CODEX_PERMISSION_CURRENT_MARKER in raw
                break
        if row is not None:
            break
    with contextlib.suppress(Exception):
        session.send_key("escape")
        session.pump(1.0)
    return row, has_current


def codex_permission_default_writes(home, changed_paths):
    """**发生变化**的配置文件里有没有全局默认权限写入。

    只看差异清单里的路径 —— 未变化的文件不算「写入」。只扫文本配置面
    (`.toml` / `.json`)，不扫二进制状态库。
    """
    hits = []
    for relative in changed_paths:
        path = Path(home) / relative
        if not path.is_file():
            continue
        if path.suffix not in (".toml", ".json"):
            continue
        if relative.endswith("kaya-model-catalog.json"):
            continue
        try:
            content = path.read_text(errors="replace")
        except OSError:
            continue
        if any(key in content for key in _CODEX_PERMISSION_DEFAULT_KEYS):
            hits.append(relative)
    return hits


def codex_default_writes(home, changed_paths):
    """**发生变化**的配置文件里有没有全局默认模型写入。

    只看差异清单里的路径 —— 未变化的文件不算「写入」（`config.toml` 里
    本来就写着默认模型，逐字未变时不是写入）。只扫文本配置面
    (`.toml` / `.json`)，不扫二进制状态库。
    """
    hits = []
    for relative in changed_paths:
        path = Path(home) / relative
        if not path.is_file():
            continue
        if path.suffix not in (".toml", ".json"):
            continue
        if relative.endswith("kaya-model-catalog.json"):
            continue
        try:
            content = path.read_text(errors="replace")
        except OSError:
            continue
        if any(key in content for key in _CODEX_MODEL_DEFAULT_KEYS):
            hits.append(relative)
    return hits


def tri_state(value):
    """三态：None 保持未知（JSON null），只有真实 bool 才落 true/false。

    其它类型一律拒绝 —— 静默把非 bool 折成布尔会让「未知」看起来像「已否证」。
    """
    if value is None:
        return None
    if isinstance(value, bool):
        return value
    raise TypeError(f"expected bool or None, got {type(value).__name__}")


def compare_observed(left, right):
    """两个**可缺失**的观测值比较：缺一个 → None（未知）；齐全 → bool。

    **不能**写成 `tri_state(a is not None and b is not None and a == b)` ——
    and 链**永远**给 bool，「没观测到」会被折成 False（= 明确矛盾）：
    报告分不出「未知」与「矛盾」，而重试判据又把 False 当矛盾 →
    「没观测到」的档位永远不会被重跑。
    """
    if left is None or right is None:
        return None
    return left == right


def codex_model_unchanged(before_model, after_model):
    """思考字段:模型是否**没变**（缺观测 → None = 未知）。"""
    return compare_observed(before_model, after_model)


def codex_second_instance_unchanged(before, after):
    """思考字段:并发第二实例是否**没变**（缺观测 → None = 未知）。"""
    return compare_observed(before, after)


def codex_fresh_default_unchanged(default_observation, before_effort, before_model):
    """思考字段:全新默认实例是否仍与 A 的起点一致（缺观测 → None = 未知）。

    比较两件事:默认**档位**与默认**模型**。任一输入缺观测 → 未知。
    """
    if default_observation is None:
        return None
    default_effort = default_observation.get("reasoning")
    default_model = default_observation.get("model")
    if default_effort is None or default_model is None:
        return None
    if before_effort is None or before_model is None:
        return None
    return default_effort == before_effort and default_model == before_model


def compare_observation_signals(before, after):
    """比较两次观察信号，给出「未变化」的结论。

    任一观察帧来自被截断的 tail 时返回 None（未知）：不完整的屏幕重建不能
    支持 session-only 这类肯定结论 —— 丢掉的那段里发生的变化本来就看不见。
    """
    if before is None or after is None:
        return None
    if before.get("truncated") or after.get("truncated"):
        return None
    return before == after


def field_evidence(field, target, version, before, after, second_instance_unchanged,
                   fresh_default_unchanged, diff, field_effect="not_proven"):
    """字段证据骨架。

    默认**永远不声明字段已生效** —— 基座只提供证据容器。调用方只有在拿到
    完整的新鲜证据（当前实例切换 + 同 HOME 第二实例不变 + 全新默认实例
    不变 + 配置无未声明写入）后，才可以显式传入 `field_effect`。
    """
    return {
        "field": field,
        "target": target,
        "version": version,
        "before": before,
        "after": after,
        "second_instance_unchanged": tri_state(second_instance_unchanged),
        "fresh_default_unchanged": tri_state(fresh_default_unchanged),
        "config_diff": list(diff),
        "field_effect": field_effect,
    }


def render_frame(data, rows, cols, truncated=False):
    """把 PTY 字节渲染成文本帧与样式。渲染在独立 node 进程内完成，不落盘。"""
    node = shutil.which("node")
    if not node:
        raise RendererUnavailable("node executable not found; cannot render terminal frames")
    if not HEADLESS_BUNDLE.is_file():
        raise RendererUnavailable("@xterm/headless is not installed; cannot render terminal frames")
    payload = json.dumps({"rows": int(rows), "cols": int(cols),
                          "base64": base64.b64encode(bytes(data)).decode("ascii")})
    completed = subprocess.run([node, str(RENDERER)], input=payload.encode("utf-8"),
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                               env=_renderer_env(), timeout=30)
    if completed.returncode != 0:
        detail = completed.stderr.decode(errors="replace").strip()[-2000:]
        raise RuntimeError(f"headless renderer failed ({completed.returncode}): {detail}")
    try:
        parsed = json.loads(completed.stdout.decode("utf-8"))
    except ValueError as error:
        raise RuntimeError(f"headless renderer returned invalid JSON: {error}")
    return Frame(parsed.get("text", ""), _coalesce_styles(parsed.get("styles", [])), bytes(data),
                 truncated=truncated)


class TuiSession:
    """一个受控 PTY 会话：有界输入、结构化按键、逐步等待新帧、幂等回收。"""

    def __init__(self, command, cwd=None, env=None, rows=50, cols=160):
        self.command = [str(part) for part in command]
        self.rows, self.cols = int(rows), int(cols)
        self.env = dict(MINIMAL_ENV) if env is None else dict(env)
        self.cwd = str(cwd) if cwd is not None else None
        self.buffer = bytearray()
        self.truncated = False
        self.dropped_bytes = 0
        self.closed = False
        self._cached = None
        self.master, self.slave = pty.openpty()
        fcntl.ioctl(self.slave, termios.TIOCSWINSZ, struct.pack("HHHH", self.rows, self.cols, 0, 0))
        try:
            self.proc = subprocess.Popen(self.command, start_new_session=True, cwd=self.cwd,
                                        env=self.env, stdin=self.slave, stdout=self.slave, stderr=self.slave)
        except BaseException:
            os.close(self.master)
            os.close(self.slave)
            raise
        os.close(self.slave)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()
        return False

    def _require_open(self):
        if self.closed:
            raise RuntimeError("terminal session is closed")

    def send_text(self, text):
        """发送测试自有的 ASCII 命令正文；控制字符一律拒绝（换行用 send_key）。"""
        self._require_open()
        if not isinstance(text, str) or not text:
            raise ValueError("text input must be a non-empty string")
        if len(text) > TEXT_LIMIT:
            raise ValueError(f"text input exceeds the bounded limit of {TEXT_LIMIT} characters")
        try:
            text.encode("ascii")
        except UnicodeEncodeError as error:
            raise ValueError("text input must be printable ASCII") from error
        if any(ord(char) < 0x20 or ord(char) == 0x7F for char in text):
            raise ValueError("text input must not contain control characters")
        os.write(self.master, text.encode("ascii"))

    def send_key(self, key):
        """只发送闭集内的结构化按键。"""
        self._require_open()
        if key not in KEY_SEQUENCES:
            raise ValueError(f"unsupported key: {key!r}")
        os.write(self.master, KEY_SEQUENCES[key])

    def pump(self, timeout=2):
        """在单调时钟截止前吸收新输出；返回是否有新字节。

        只保留最近 MAX_PTY_BYTES 字节（tail 窗口），超出的最旧字节被丢弃并
        标记 truncated —— 报告与渲染输入因此都有明确上限。
        """
        self._require_open()
        deadline = time.monotonic() + max(0.0, float(timeout))
        received = False
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            ready, _, _ = select.select([self.master], [], [], min(0.05, remaining))
            if not ready:
                if received:
                    break  # 已经拿到一帧的输出，静默一小段即认为这一帧到齐
                continue
            try:
                block = os.read(self.master, 65536)
            except OSError as error:
                if error.errno == errno.EIO:
                    break
                raise
            if not block:
                break
            self.buffer.extend(block)
            if len(self.buffer) > MAX_PTY_BYTES:
                overflow = len(self.buffer) - MAX_PTY_BYTES
                del self.buffer[:overflow]
                self.dropped_bytes += overflow
                self.truncated = True
            received = True
        return received

    def current_frame(self):
        """渲染当前累积的字节；内容未变时复用上一帧，不重复起 node。"""
        snapshot = bytes(self.buffer)
        if self._cached is not None and self._cached[0] == snapshot:
            return self._cached[1]
        frame = render_frame(snapshot, self.rows, self.cols, truncated=self.truncated)
        self._cached = (snapshot, frame)
        return frame

    def read_frame(self, timeout=2):
        """等待新输出或超时，然后渲染当前画面。"""
        self.pump(timeout)
        return self.current_frame()

    def close(self):
        """幂等收尾：始终杀进程组并等待直接子进程。"""
        if self.closed:
            return
        self.closed = True
        with contextlib.suppress(OSError):
            os.close(self.master)
        reap_group(self.proc)


class Sandbox:
    def __init__(self, root, installs, port, opencode_extra_models=0):
        self.root = Path(root).resolve()
        # **临时根所有权**:根在本进程的回收表里 ⇒ 本沙箱负责回收它。
        # 终结器在对象离开作用域时触发(正常返回 / 异常抛出都覆盖),
        # `atexit` 再兜一次底 —— 一次 live 跑批不再留下孤儿目录。
        self.owns_root = str(self.root) in _OWNED_ROOTS
        if self.owns_root:
            weakref.finalize(self, release_tempdir, str(self.root))
        self.run = self.root / "run"
        self.installs = [str(item) for item in installs]
        self.port = port
        self.home, self.temp, self.work = [self.run / name for name in ["home", "tmp", "work"]]
        for directory in [self.home, self.temp, self.work]:
            directory.mkdir(parents=True)
        self.env = isolated_env(self.home, self.temp, port)
        for key in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME", "CLAUDE_CONFIG_DIR", "KIMI_HOME", "KIMI_CODE_HOME", "CODEX_HOME"]:
            Path(self.env[key]).mkdir(parents=True, exist_ok=True)
        self.profile = self.root / "policy.sb"
        self.profile.write_text(sandbox_profile(str(self.root), installs, [port]))
        self.proven = False
        self.codex_ready = False
        # 配置只来自明确的测试白名单；不复制任何用户文件或认证记录。
        (self.home / ".claude/settings.json").write_text(json.dumps({"model": "claude-sonnet-4"}))
        (self.home / ".claude.json").write_text(json.dumps({"hasCompletedOnboarding": True,
            "projects": {str(self.work): {"hasTrustDialogAccepted": True}}}))
        (self.home / ".kimi-code/config.toml").write_text(
            f'default_model = "live-a"\n[providers.mock]\ntype = "openai_legacy"\nbase_url = "http://127.0.0.1:{port}/v1"\napi_key = "sk-kaya-isolated-fake-never-valid"\n'
            # `protocol` 是 Kimi Code 2.5.0 的硬要求（缺它 → 起会话时报
            # 「must declare a wire protocol」）。`capabilities` /
            # `support_efforts` 决定模型**是否渲染思考档位段** —— 实测:
            # 不声明 → footer 里没有 `thinking:` 段、`/effort` 只有 `[ Off ]`;
            # 声明 → footer 渲染 `thinking: high`、`/effort` 给出完整档位行。
            # 真实用户的模型都支持思考，所以 fixture 按「支持思考」建模。
            '[models.live-a]\nprovider = "mock"\nmodel = "live-a"\nprotocol = "openai_responses"\n'
            'capabilities = ["tool_use", "thinking"]\n'
            'support_efforts = ["minimal", "low", "medium", "high", "xhigh", "max"]\n'
            'max_context_size = 32768\n'
            '[models.live-b]\nprovider = "mock"\nmodel = "live-b"\nprotocol = "openai_responses"\n'
            'capabilities = ["tool_use", "thinking"]\n'
            'support_efforts = ["minimal", "low", "medium", "high", "xhigh", "max"]\n'
            'max_context_size = 32768\n')
        opencode = self.home / ".config/opencode"
        opencode.mkdir()
        # 追加的额外模型(默认 0):让**目标行不在可见区** —— 真机的
        # `/models` 列表只渲染当前窗口,条目多到一定程度目标就滚出窗口,
        # 搜索兜底才真的被用上(搜索路径必须有真机证据)。
        self.opencode_extra_models = max(0, int(opencode_extra_models))
        # **生产同款形态**(2026-11-06):opencode 的模型条目 `name` = 目录里
        # 的**完整行锚点**(`provider 名 (模型 id)`)—— kaya 的
        # `agent_config::opencode_apply` 写的就是这个(`models[].name`)。
        # picker 的行因此带 provider 维度,锚点定位不需要猜。
        (opencode / "opencode.json").write_text(json.dumps({"autoupdate": False,
            "model": "mock/live-a", "provider": {"mock": {"npm": "@ai-sdk/openai-compatible",
            "name": "isolated mock", "options": {"baseURL": f"http://127.0.0.1:{port}/v1", "apiKey": "sk-kaya-isolated-fake-never-valid"},
            "models": {**{
                       "live-a": {"id": "live-a", "name": "isolated mock (live-a)",
                                  "options": {"reasoningEffort": "high"},
                                  "variants": {level: {"settings": {"reasoningEffort": level}}
                                               for level in ["high", "low", "max", "medium", "xhigh"]}},
                       "live-b": {"id": "live-b", "name": "isolated mock (live-b)",
                                  "options": {"reasoningEffort": "high"},
                                  "variants": {level: {"settings": {"reasoningEffort": level}}
                                               for level in ["high", "low", "max", "medium", "xhigh"]}}},
                      **{f"live-m{index}": {"id": f"live-m{index}",
                                             "name": f"isolated mock (live-m{index})"}
                         for index in range(self.opencode_extra_models)}}}}}))
        # 初始配置**不带**目录指针 —— 目录文件要等 `prepare_codex` 用内置
        # 目录生成后才写（指针指向不存在的文件会让 codex 起不来）。
        (self.home / ".codex/config.toml").write_text(self.codex_config_text(with_catalog=False))

    def close(self):
        """显式释放**本进程拥有**的临时根（幂等）。

        不拥有根的沙箱（`TemporaryDirectory` 上下文建的）什么都不做 ——
        那些根由上下文管理器负责。
        """
        if self.owns_root:
            release_tempdir(str(self.root))
            self.owns_root = False

    # ── Codex fixture ────────────────────────────────────────────────
    def codex_provider_block(self):
        """codex 的自定义 provider 块（只连本次回环 mock）。"""
        return ('[model_providers.mock]\nname = "isolated mock"\n'
                f'base_url = "http://127.0.0.1:{self.port}/v1"\n'
                'env_key = "OPENAI_API_KEY"\nwire_api = "responses"\n')

    def codex_config_text(self, with_catalog=False):
        """codex 的隔离配置。

        模型写成 **`kaya/<别名>`** —— 与生产侧一致（网关形态下 agent 配置里
        放的是网关别名，不是上游模型名；裸名会被网关 400）。别名必须出现在
        codex 自己的模型目录里，否则 `/model <别名>` 直接被拒（实测
        0.166.0：`Model 'kaya/live-b' is unavailable.`），所以配置还指向一个
        本地 `model_catalog_json`。
        """
        head = 'model = "kaya/live-a"\nmodel_provider = "mock"\n'
        if with_catalog:
            catalog = Path(self.home) / ".codex/kaya-model-catalog.json"
            head += f'model_catalog_json = "{catalog}"\n'
        return head + self.codex_provider_block()
    def prepare_codex(self, command):
        """生成 codex 的 kaya 别名目录（身份与逐模型 reasoning 档位都显式投影）。

        donor 取自**同一个隔离 HOME** 里的 `codex debug models`（内置目录）——
        绝不读用户目录。catalog 只输出两个 `kaya/<别名>` 条目：slug 是
        **别名**，display_name 是「provider 名 (模型 id)」这一整行锚点。
        """
        if self.codex_ready:
            return
        config_path = Path(self.home) / ".codex/config.toml"
        # 先用「无目录指针」的最小配置取 donor（内置目录）。
        config_path.write_text('model_provider = "mock"\n' + self.codex_provider_block())
        donor = codex_catalog_donor(self, command)
        catalog = {"models": [codex_catalog_entry(donor, alias, anchor, priority, efforts, default)
                              for alias, anchor, priority, efforts, default in CODEX_MODEL_CATALOG]}
        catalog_path = Path(self.home) / ".codex/kaya-model-catalog.json"
        catalog_path.write_text(json.dumps(catalog, ensure_ascii=False, indent=2))
        config_path.write_text(self.codex_config_text(with_catalog=True))
        self.codex_ready = True

    def _capture(self, command, timeout, max_output=65536):
        with child_process(command, cwd=self.work, env=self.env, stdin=subprocess.DEVNULL,
                           stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as proc:
            try:
                output, _ = proc.communicate(timeout=timeout)
                return {"exit": proc.returncode, "output": output.decode(errors="replace")[-max_output:]}
            except subprocess.TimeoutExpired:
                return {"exit": "timeout", "output": "deadline exceeded"}

    def prove(self, port):
        # 策略生成 / 探针编译与执行全在 seatbelt_policy(Task 3 单一实现源,
        # 与桌面 PTY 沙箱闸共用);本方法只把结果落到 harness 既有报告形态
        # (exit / output / profile / signal)并置 proven 闸。
        outcome = verify(str(self.root), self.installs, [port])
        result = outcome["detail"]
        if outcome["proven"]:
            self.proven = True
        return result

    def command(self, command):
        if not self.proven:
            raise RuntimeError("OS isolation has not been proven; zero CLI launches")
        return ["/usr/bin/sandbox-exec", "-f", str(self.profile), *map(str, command)]

    def capture(self, command, timeout=10, max_output=65536):
        return self._capture(self.command(command), timeout, max_output=max_output)

    def open_tui(self, command, rows=50, cols=160):
        """在已证明的隔离里开一个交互会话；隔离未证明时零 CLI 启动。"""
        if not self.proven:
            raise RuntimeError("OS isolation has not been proven; zero CLI launches")
        return TuiSession(self.command(command), cwd=self.work, env=self.env, rows=rows, cols=cols)

    def capture_default(self, command, timeout=10, prepare=None):
        """在全新默认状态实例上采集基线；不复用当前实例已改过的配置。"""
        if not self.proven:
            raise RuntimeError("OS isolation has not been proven; zero CLI launches")
        with tempfile.TemporaryDirectory(prefix="kaya-native-default-") as root:
            fresh = Sandbox(root, self.installs, self.port)
            proof = fresh.prove(self.port)
            if not fresh.proven:
                return {"exit": "isolation_unproven", "detail": proof, "instance": "fresh_default"}
            if prepare is not None:
                prepare(fresh)
            result = fresh.capture(command, timeout)
            result["instance"] = "fresh_default"
            result["manifest"] = manifest(fresh.home)
            return result

    def tui(self, command, timeout=8):
        # 此探测只采启动门槛，不将送键或静态字符串误当字段生效。
        session = self.open_tui(command)
        try:
            deadline = time.monotonic() + timeout
            while session.proc.poll() is None and time.monotonic() < deadline:
                session.pump(0.5)
            result = {"exit": session.proc.poll(),
                      "session_alive": session.proc.poll() is None,
                      "output": bytes(session.buffer).decode(errors="replace"),
                      "output_truncated": session.truncated,
                      "field_effect": "not_proven"}
            try:
                result["frame"] = frame_summary(session.current_frame())
            except RendererUnavailable as error:
                # 渲染依赖缺失不掩盖启动门槛本身，但必须显式说明没有样式证据。
                result["frame"] = None
                result["frame_error"] = str(error)
            return result
        finally:
            session.close()

    def _instance_signal(self, session):
        """实例的可见状态信号（渲染帧的文本与样式 + 截断事实）。

        渲染不可用、进程已退出或画面为空时返回 None —— 观测不到就没有结论。
        截断事实必须随信号一起传出去：由不完整 tail 重建的屏幕不支持任何
        肯定结论，丢掉这个标记会让「未知」被误读成「已否证/已证实」。
        """
        if session.proc.poll() is not None:
            return None
        try:
            frame = session.current_frame()
        except RendererUnavailable:
            return None
        if not frame.text.strip():
            return None
        return {"text": frame.text, "styles": frame.evidence_styles(),
                "truncated": bool(frame.truncated), "dropped_bytes": int(session.dropped_bytes)}

    def dual_instance_probe(self, command, timeout=8, session_factory=None):
        """同一临时 HOME 下并发两个实例；只记录观测，不做任何字段操作。

        两次观察之间必须真实重读第二实例，否则比较恒真（假阳性）。
        second_instance_unchanged 只有在两次都拿到可比较且未被截断的可见状态时
        才是 true/false；否则一律 None（未知）—— 截断帧由不完整 tail 重建，
        不能支持 session-only 的肯定结论。
        """
        result = {"instances": 2, "second_instance_unchanged": None,
                  "second_instance_observable": False,
                  "second_instance_truncated": False,
                  "second_instance_dropped_bytes": 0,
                  "scope": "launch_only_no_field_operation", "field_effect": "not_proven"}
        factory = session_factory or self.open_tui
        first = second = None
        try:
            first = factory(command)
            second = factory(command)
            # 三个观察窗口共用 timeout 预算，避免并发探测把真机套件拖长。
            window = max(0.5, float(timeout) / 3)
            # 观察窗口 1
            second.pump(window)
            before = self._instance_signal(second)
            # 中间窗口：第一个实例活动
            first.pump(window)
            # 观察窗口 2：真实重读第二实例
            second.pump(window)
            after = self._instance_signal(second)
            result["second_instance_started"] = second.proc.poll() is None
            # 截断事实必须暴露：结果里没有它，读者无法判断结论是否可信。
            result["second_instance_truncated"] = bool(
                (before or {}).get("truncated") or (after or {}).get("truncated"))
            result["second_instance_dropped_bytes"] = max(
                (before or {}).get("dropped_bytes", 0), (after or {}).get("dropped_bytes", 0))
            result["second_instance_observable"] = (
                before is not None and after is not None and not result["second_instance_truncated"])
            result["second_instance_unchanged"] = compare_observation_signals(before, after)
            try:
                first_frame = first.current_frame()
                second_frame = second.current_frame()
                result["first_frame_styles"] = first_frame.evidence_styles()
                result["second_frame_styles"] = second_frame.evidence_styles()
                result["first_frame_truncated"] = bool(first_frame.truncated)
                result["second_frame_truncated"] = bool(second_frame.truncated)
            except RendererUnavailable as error:
                result["frame_error"] = str(error)
        except Exception as error:
            result["error"] = f"{type(error).__name__}: {error}"
        finally:
            for session in (first, second):
                if session is not None:
                    with contextlib.suppress(Exception):
                        session.close()
        return result


def _kimi_ready(session, timeout=60):
    """把隔离里的 Kimi 拉到可操作状态：信任目录 + 等状态栏出现。"""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        frame = session.read_frame(timeout=2)
        text = frame.text
        if "Trust this folder" in text:
            session.send_key("enter")
            continue
        if "Preparing" in text:
            continue
        if kimi_footer(text) is not None:
            return True
    return False


def _kimi_open_picker(session, timeout=30, attempts=3, title=KIMI_PERMISSION_TITLE,
                      command="/permission"):
    """打开原生 picker，等它真的出现在屏上。

    实测:Enter 偶尔会被 TUI 吞掉 —— composer 里 `/permission` 还在,但弹层
    没开(输入回显在,提交没生效)。所以**有界重发 Enter**(最多 3 次),
    每次都重新等弹层;一旦弹层出现就停(不会重复提交)。
    """
    session.send_text(command)
    session.pump(1.5)
    deadline = time.monotonic() + timeout
    for _ in range(attempts):
        session.send_key("enter")
        remaining = max(0.0, deadline - time.monotonic())
        window = min(8.0, max(1.0, remaining / max(1, attempts - _)))
        end = time.monotonic() + window
        while time.monotonic() < end:
            frame = session.read_frame(timeout=1.5)
            if title in frame.text:
                return frame
    return None


def _kimi_open_effort_picker(session, timeout=30, attempts=3):
    """打开 `/effort` picker(思考档位)。"""
    return _kimi_open_picker(session, timeout=timeout, attempts=attempts,
                             title=KIMI_EFFORT_TITLE, command="/effort")


def _kimi_wait_picker_closed(session, timeout=20, title=KIMI_PERMISSION_TITLE):
    """等 picker 关闭（提交被接受 → 弹层消失）。"""
    deadline = time.monotonic() + timeout
    frame = session.current_frame()
    while time.monotonic() < deadline:
        frame = session.read_frame(timeout=1.5)
        if title not in frame.text:
            return frame
    return frame


def kimi_permission_evidence(command, port, roots):
    """Kimi Permission 三实例验收（真实隔离会话）。

    每个目标证明四件事，缺一不可：
    1. **A 变了**：当前实例切到了目标（新鲜证据）；
    2. **B 不变**：**与 A 并发运行**的第二个实例，在 A 操作之前 / 之后
       读到的权限段一致 —— 「A 改的时候 B 正在跑」才是 session-only 的
       真实含义（先后起停的两个实例证明不了这件事）；
    3. **C 默认不变**：全新临时 HOME 的新实例仍是默认档；
    4. **配置无未声明写入**：A/B 都稳定之后的 HOME 基线 → 操作后的差异
       只落在精确、最小的白名单里（日志 / 本地缓存），且临时 HOME 里
       没有任何 Permission / 思考档位的默认值写入，`config.toml` 逐字未变。

    另外单独证明 **Plan 来源可观测**：状态栏必须能读出 `plan` —— 否则
    运行时配置适配器那道「Plan 时零按键」的闸在生产上是**盲的**。

    任何一条不成立 → 该目标的 `field_effect` 保持 `not_proven`（不谎报）。
    """
    entries = []
    for target, label in KIMI_PERMISSION_TARGETS:
        entries.append(_kimi_field_target(
            command, port, roots, "permission", target, label,
            kimi_permission_status, _kimi_apply_permission))
    plan = _kimi_plan_source(command, port, roots)
    proven = (entries and all(entry.get("field_effect") == "proven" for entry in entries)
              and plan.get("plan_observable") is True)
    return {"targets": entries, "plan_source": plan,
            "field_effect": "proven" if proven else "not_proven"}


def kimi_thinking_evidence(command, port, roots):
    """Kimi 思考档位的三实例验收（真实隔离会话）。

    与 Permission 同一套判据（A 改 / **并发** B 不变 / C 默认不变 /
    配置无未声明写入）。生效证据取**重开 `/effort` picker 的当前档位**
    （方括号），与 Rust 适配器的核验口径一致 —— 状态栏的 `thinking:` 段
    只在模型声明了思考能力时才渲染，不能当权威来源。
    """
    entries = []
    for target, label in KIMI_EFFORT_TARGETS:
        entries.append(_kimi_field_target(
            command, port, roots, "thinking", target, label,
            kimi_thinking_status, _kimi_apply_thinking))
    proven = entries and all(entry.get("field_effect") == "proven" for entry in entries)
    return {"targets": entries, "field_effect": "proven" if proven else "not_proven"}


def _kimi_plan_source(command, port, roots):
    """Plan 来源可观测性:Shift+Tab 进 Plan 后,状态栏必须读出 `plan`。"""
    result = {"plan_observable": False, "status": None, "error": None}
    sandbox = Sandbox(owned_tempdir(prefix="kaya-native-kimi-plan-"), roots, port)
    proof = sandbox.prove(port)
    if not sandbox.proven:
        result["error"] = "isolation_unproven"
        return result
    session = sandbox.open_tui(command)
    try:
        if not _kimi_ready(session):
            result["error"] = "not_ready"
            return result
        session.send_key("backtab")
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            frame = session.read_frame(timeout=1.5)
            status = kimi_permission_status(frame.text)
            if status == "plan":
                result["plan_observable"] = True
                result["status"] = status
                return result
        result["status"] = kimi_permission_status(session.current_frame().text)
        result["error"] = "plan_not_observable"
    finally:
        with contextlib.suppress(Exception):
            session.close()
    return result


def _kimi_apply_permission(session, target, label):
    """在 A 上完成 Permission 切换,返回 (新状态, error)。"""
    frame = _kimi_open_picker(session)
    if frame is None:
        return None, "picker_not_open"
    target_index = KIMI_PERMISSION_OPTIONS.index(label)
    focused = kimi_focused_option(frame.text)
    if focused is None:
        return None, "no_focus_row"
    for _ in range(abs(target_index - focused)):
        session.send_key("down" if target_index > focused else "up")
        session.pump(0.8)
    frame = session.read_frame(timeout=2)
    if kimi_focused_option(frame.text) != target_index:
        return None, "focus_not_on_target"
    session.send_key("enter")
    frame = _kimi_wait_picker_closed(session)
    if KIMI_PERMISSION_TITLE in frame.text:
        return None, "picker_not_closed"
    return kimi_permission_status(frame.text), None


def _kimi_apply_thinking(session, target, label):
    """在 A 上完成思考档位切换,返回 (新档位, error)。

    生效证据 = **重开 `/effort` picker 的当前档位**(方括号)—— 与 Rust
    适配器的核验口径一致;状态栏的 `thinking:` 段只当参考。
    """
    frame = _kimi_open_effort_picker(session)
    if frame is None:
        return None, "picker_not_open"
    current, order = kimi_effort_row(frame.text)
    if not current or not order:
        return None, "no_effort_row"
    if target not in order:
        return None, "target_not_offered"
    if current != target:
        for _ in range(abs(order.index(target) - order.index(current))):
            session.send_key("right" if order.index(target) > order.index(current) else "left")
            session.pump(0.8)
        frame = session.read_frame(timeout=2)
        current, _ = kimi_effort_row(frame.text)
        if current != target:
            return None, "focus_not_on_target"
    # Alt+S = session-only 提交(页脚写明 `Alt+S session-only`)。
    session.send_key("alt+s")
    frame = _kimi_wait_picker_closed(session, title=KIMI_EFFORT_TITLE)
    if KIMI_EFFORT_TITLE in frame.text:
        return None, "picker_not_closed"
    # 重开 picker 读当前档位(权威证据),并证明它真的关了。
    frame = _kimi_open_effort_picker(session)
    if frame is None:
        return None, "reopen_failed"
    level, _ = kimi_effort_row(frame.text)
    session.send_key("escape")
    session.pump(1.0)
    return level, None


def _kimi_field_target(command, port, roots, field, target, label, status_of, operate):
    """单个目标的四段验收(A / **并发** B / C / 配置)。

    A 与 B **同时运行**:先记 B-before,再操作 A,再记 B-after —— 证明的是
    「A 改的时候 B 正在跑且没被影响」,而不是「B 是在 A 改完之后才起的」。
    """
    result = {"field": field, "target": target, "picker_label": label,
              "version": "unknown", "before": None, "after": None,
              "second_instance_before": None, "second_instance_after": None,
              "second_instance_unchanged": None,
              "fresh_default_status": None, "fresh_default_unchanged": None,
              "config_diff": [], "config_allowlist_violations": [],
              "default_writes": [], "config_toml_unchanged": None,
              "field_effect": "not_proven"}
    sandbox = Sandbox(owned_tempdir(prefix="kaya-native-kimi-"), roots, port)
    proof = sandbox.prove(port)
    if not sandbox.proven:
        result["error"] = "isolation_unproven"
        result["detail"] = proof.get("output", "")[:400]
        return result
    version_capture = sandbox.capture([*command, "--version"], timeout=20)
    output = version_capture.get("output") or ""
    result["version"] = output.strip().splitlines()[0] if output.strip() else "unknown"
    first = sandbox.open_tui(command)
    second = sandbox.open_tui(command)
    baseline = {}
    error = None
    try:
        if not _kimi_ready(first):
            error = "instance_a_not_ready"
        elif not _kimi_ready(second):
            error = "instance_b_not_ready"
        else:
            # B 在 **A 操作之前**的观测 —— B 与 A 并发运行中。
            result["second_instance_before"] = kimi_observation(second, status_of)
            result["before"] = kimi_observation(first, status_of)
            # A/B 都稳定之后的 HOME 基线(启动期产物此时已在基线里)。
            baseline = kimi_stable_manifest(sandbox.home)
            value, error = operate(first, target, label)
            result["after"] = value
            # B 在 **A 操作之后**的观测 —— 同一个仍在运行的 B。
            result["second_instance_after"] = kimi_observation(second, status_of)
    finally:
        for session in (first, second):
            with contextlib.suppress(Exception):
                session.close()
    if error:
        result["error"] = error
        return result
    result["second_instance_unchanged"] = tri_state(
        result["second_instance_before"] is not None
        and result["second_instance_after"] is not None
        and result["second_instance_before"] == result["second_instance_after"])
    # C：全新默认 HOME 的新实例 —— 必须是**默认档**。
    fresh = Sandbox(owned_tempdir(prefix="kaya-native-kimi-default-"), roots, port)
    fresh_proof = fresh.prove(port)
    if not fresh.proven:
        result["error"] = "fresh_default_isolation_unproven"
        return result
    default = fresh.open_tui(command)
    try:
        if not _kimi_ready(default):
            result["error"] = "fresh_default_not_ready"
            return result
        default_status = kimi_observation(default, status_of)
    finally:
        with contextlib.suppress(Exception):
            default.close()
    result["fresh_default_status"] = default_status
    result["fresh_default_unchanged"] = tri_state(
        default_status == result["before"] if default_status is not None else None)
    # 配置：基线 → 操作后的清单差异；只允许白名单内的日志 / 缓存产物。
    after = kimi_stable_manifest(sandbox.home)
    result["config_diff"] = config_diff(baseline, after)
    result["config_allowlist_violations"] = kimi_config_allowlist_violations(result["config_diff"])
    result["default_writes"] = kimi_default_writes(sandbox.home)
    result["config_toml_unchanged"] = tri_state(
        baseline.get(".kimi-code/config.toml") == after.get(".kimi-code/config.toml"))
    proven = (
        result["after"] == target
        and result["second_instance_unchanged"] is True
        and result["fresh_default_unchanged"] is True
        and result["config_toml_unchanged"] is True
        and not result["config_allowlist_violations"]
        and not result["default_writes"]
    )
    if proven:
        result["field_effect"] = "proven"
    else:
        result["error"] = result.get("error", "evidence_incomplete")
    return result


class Mock(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(b'{"data":[{"id":"live-a"},{"id":"live-b"}]}')

    def do_POST(self):
        self.send_response(401)
        self.end_headers()
        self.wfile.write(b'{"error":{"message":"isolated mock: no model execution"}}')

    def log_message(self, *_):
        pass  # no request bodies/headers in logs



# ---------------------------------------------------------------------------
# OpenCode:当前会话模型切换(样式焦点证据)
# ---------------------------------------------------------------------------
#
# OpenCode 的 `/models` 对话框把**行焦点渲染成背景色** —— 纯文本画面里
# 没有焦点标记,拿 `●`(当前模型)当焦点会把 Enter 提交到**别的模型**上。
# 下面这组函数用**样式帧**(逐格背景)复刻生产适配器的判定,并给真机验收
# 提供同一套证据。
#
# 隔离 fixture 的模型显示名 = **完整行锚点**(`provider 名 (模型 id)`)——
# 与生产上 kaya 写进 opencode 配置的 `models[].name` 同款,所以行定位
# 自带 provider 维度。

# 别名 → 完整行锚点(生产形态:`provider 名 (模型 id)`)。
OPENCODE_MODEL_ANCHORS = {
    "mock/live-a": "isolated mock (live-a)",
    "mock/live-b": "isolated mock (live-b)",
    "mock/live-m9": "isolated mock (live-m9)",
}
OPENCODE_MODEL_TARGET = "mock/live-b"
OPENCODE_MODEL_DEFAULT = "mock/live-a"

# A/B 都稳定之后的 HOME 基线 → 操作后的差异**只允许**落在这张白名单里。
# 全是**会话期运行态**(日志 / 缓存 / 会话文件 / 锁),不是「配置」;
# `opencode.json` 与任何默认值相关的路径都**不在**其中 —— 一旦出现就是
# 「未声明变化」,不得判 proven。
OPENCODE_CONFIG_ALLOWLIST = (
    "log/",
    "cache/",
    "storage/",
    "data/",
    "sessions/",
    "share/",
    "state/",
)


def _opencode_explicit_backgrounds(frame):
    """样式帧里**显式背景**的区间(默认背景不算)。

    headless 渲染器只吐显式背景的格子,所以这里只需要滤掉 `bg == 0`
    (显式黑)这种边角形态。
    """
    return [span for span in frame.styles if span.get("bg")]


def opencode_modal(frame):
    """`/models` 对话框的**弹层**:标题行 + 本体列区间 + 本体背景。

    弹层由**标题行的背景区间**圈定(标题行上恰好一段显式背景)——
    不用文本列号推算(列区间会随终端宽度变)。
    """
    lines = frame.text.split("\n")
    title = None
    for index, line in enumerate(lines):
        if line.strip().lower().startswith("select model"):
            title = index
    if title is None:
        return None
    body = [span for span in _opencode_explicit_backgrounds(frame) if span["row"] == title]
    if len(body) != 1:
        return None
    span = body[0]
    return {"title_row": title, "start": span["start"], "end": span["end"],
            "background": span["bg"]}


def opencode_modal_rows(frame, modal):
    """弹层绘制的行(从标题行往下连续的一段)。"""
    rows = []
    row = modal["title_row"]
    while row < 1000:
        drawn = any(span["row"] == row
                    and span["start"] < modal["end"] and span["end"] > modal["start"]
                    for span in _opencode_explicit_backgrounds(frame))
        if not drawn:
            break
        rows.append(row)
        row += 1
    return rows


def opencode_focused_row(frame, modal, rows):
    """弹层里**唯一**带非弹层背景的行(= 焦点行)。

    零行(焦点在可见区之外)/ 多行(焦点样式不唯一)⇒ None(不提交)。
    """
    hits = []
    for row in rows:
        backgrounds = {span["bg"] for span in _opencode_explicit_backgrounds(frame)
                       if span["row"] == row
                       and span["start"] < modal["end"] and span["end"] > modal["start"]}
        if any(background != modal["background"] for background in backgrounds):
            hits.append(row)
    return hits[0] if len(hits) == 1 else None


def opencode_search_row(frame):
    """搜索框那一行(实测:标题下面那行写着 `Search`)。"""
    for index, line in enumerate(frame.text.split("\n")):
        if line.strip().lower() == "search":
            return index
    return None


def opencode_target_row(frame, modal, rows, anchor, exclude_row=None):
    """目标行:完整行锚点在弹层里**唯一**命中的那一行。

    `exclude_row` = 搜索框那一行:过滤之后它显示的就是**过滤词本身**,
    与目标行逐字相同 —— 不排除就会「命中两行」= 误判歧义。
    """
    lines = frame.text.split("\n")
    needle = anchor.lower()
    hits = [row for row in rows
            if row != exclude_row
            and row < len(lines) and needle in lines[row].lower()]
    return hits[0] if len(hits) == 1 else None


def opencode_current_marker_row(frame, modal, rows):
    """带「当前模型」标记(`●`)的行 —— 与焦点行**分开**判。"""
    lines = frame.text.split("\n")
    hits = [row for row in rows
            if row < len(lines) and "\u25cf" in lines[row]]
    return hits[0] if len(hits) == 1 else None


def opencode_thinking_values():
    """与生产适配器共用同一份 OpenCode 档位闭集。"""
    path = (Path(__file__).resolve().parents[3]
            / "crates/kaya-core/data/runtime_field_options.json")
    return set(json.loads(path.read_text())["opencode"]["thinking"])


def opencode_variant_default_row(frame):
    """模型提交后的 variant 弹层，仅返回唯一聚焦的 Default 行。"""
    lines = frame.text.split("\n")
    titles = [index for index, line in enumerate(lines)
              if line.strip().lower().startswith("select variant")]
    if not titles:
        return None
    title = titles[-1]
    body = [span for span in _opencode_explicit_backgrounds(frame) if span["row"] == title]
    if len(body) != 1 or title + 4 >= len(lines):
        return None
    if lines[title].strip().split() != ["Select", "variant", "esc"]:
        return None
    if lines[title + 2].strip() != "Search" or lines[title + 4].strip() != "Default":
        return None
    span = body[0]
    modal = {"title_row": title, "start": span["start"], "end": span["end"],
             "background": span["bg"]}
    allowed = {"default"} | opencode_thinking_values()
    rows = []
    row = title + 4
    while row < len(lines) and lines[row].strip().lower() in allowed:
        rows.append(row)
        row += 1
    focused = opencode_focused_row(frame, modal, rows)
    return focused if focused == title + 4 else None


def opencode_read_model(frame):
    """状态栏的模型段(实测形态:`Build · <model> <provider> [· <variant>]`)。"""
    for line in frame.text.split("\n"):
        if "Build \u00b7" not in line and "Plan \u00b7" not in line:
            continue
        segment = line.split("\u00b7", 1)[1].split("\u00b7")[0].strip()
        if segment:
            return segment
    return None


# bun 崩溃横幅(实测 opencode 崩在启动期时,屏上出现的是这段文字 ——
# 它**不是**渲染出来的 TUI,把它当成「已就绪」会得到一个已经死掉的实例)。
BUN_CRASH_MARK = "Bun has crashed"


def opencode_wait_ready(session, timeout=25):
    """等 TUI 真的渲染出来(实测首帧要 3~4s)。

    三个条件都要满足:进程还活着、画面有内容、且**不是** bun 崩溃横幅。
    """
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        session.pump(1.0)
        if session.proc.poll() is not None:
            return False
        text = session.current_frame().text
        if BUN_CRASH_MARK in text:
            return False
        if any(line.strip() for line in text.split("\n")):
            return True
    return False


def opencode_session_exit(session):
    """会话进程退出码(负值 = 被信号杀掉)。"""
    try:
        return session.proc.poll()
    except Exception:
        return None


def opencode_select_model(session, anchor):
    """用**样式焦点证据**把焦点落到目标行并提交。

    与生产适配器同一套纪律:
    1. **弹层必须先定位**(标题 + 弹层本体背景区间)—— 定位不到 ⇒ 零提交,
       更不能把完整锚点写进一个不知道是什么的输入框;
    2. 目标**不可见**时用对话框自带的 `Search` 框把它捞进来(过滤词 =
       完整行锚点),并**验证输入真的落在搜索框里**;
    3. 搜索框那一行在过滤后**显示的就是过滤词本身** —— 它必须被排除在
       「目标行」之外(否则会命中两行 = 误判歧义);
    4. 有界导航:每步重读样式帧、重新定位,焦点**唯一**落在目标行才提交。

    返回 `(frame, error, evidence)`;error 非空表示没走到目标行(**不提交**)。
    """
    evidence = {"search_used": False, "search_input_landed": None,
                "search_echo_excluded": None, "target_visible_before_search": None,
                "focus_row": None, "target_row": None}
    session.send_text("/models")
    session.pump(1.5)
    session.send_key("enter")
    session.pump(3.0)
    frame = session.current_frame()
    modal = opencode_modal(frame)
    if modal is None:
        return None, "modal_not_found", evidence
    rows = opencode_modal_rows(frame, modal)
    if not rows:
        return None, "modal_not_found", evidence
    # 搜索框行在**过滤之前**认出来(过滤之后它显示的是过滤词本身)。
    search_row = opencode_search_row(frame)
    visible_before = opencode_target_row(frame, modal, rows, anchor, search_row)
    evidence["target_visible_before_search"] = visible_before is not None
    if visible_before is None:
        # 目标不在可见区 ⇒ 搜索兜底(只允许在弹层**已定位**时)。
        if search_row is None:
            return None, "search_row_unknown", evidence
        session.send_text(anchor)
        session.pump(2.0)
        frame = session.current_frame()
        lines = frame.text.split("\n")
        landed = search_row < len(lines) and anchor in lines[search_row]
        evidence["search_used"] = True
        evidence["search_input_landed"] = bool(landed)
        if not landed:
            # 输入没进搜索框 ⇒ 键打到了别处 ⇒ 零提交。
            return None, "search_input_not_landed", evidence
        modal = opencode_modal(frame)
        if modal is None:
            return None, "modal_not_found", evidence
        rows = opencode_modal_rows(frame, modal)
        # 搜索框那一行现在也带过滤词 ⇒ 排除它之后再判「唯一命中」。
        echo_hits = [row for row in rows
                     if row != search_row and row < len(lines) and anchor in lines[row]]
        evidence["search_echo_excluded"] = len(echo_hits) == 1
    for _ in range(32):
        modal = opencode_modal(frame)
        if modal is None:
            return None, "modal_not_found", evidence
        rows = opencode_modal_rows(frame, modal)
        focused = opencode_focused_row(frame, modal, rows)
        if focused is None:
            return None, "focus_not_unique", evidence
        target = opencode_target_row(frame, modal, rows, anchor, search_row)
        evidence["focus_row"] = focused
        evidence["target_row"] = target
        if target is None:
            return None, "target_not_visible", evidence
        if focused == target:
            session.send_key("enter")
            session.pump(2.0)
            frame = session.current_frame()
            if any(line.strip().lower().startswith("select variant")
                   for line in frame.text.split("\n")):
                if opencode_variant_default_row(frame) is None:
                    return None, "variant_default_not_focused", evidence
                session.send_key("enter")
                session.pump(2.0)
            return session.current_frame(), None, evidence
        session.send_key("down" if focused < target else "up")
        session.pump(1.0)
        frame = session.current_frame()
    return None, "navigation_exhausted", evidence


def opencode_reopen_picker(session, timeout=8):
    """重开 `/models`，有界等待弹层和当前模型标记完成渲染。"""
    session.send_text("/models")
    session.pump(1.5)
    session.send_key("enter")
    deadline = time.monotonic() + timeout
    while True:
        session.pump(0.5)
        frame = session.current_frame()
        modal = opencode_modal(frame)
        if modal is not None:
            rows = opencode_modal_rows(frame, modal)
            if opencode_current_marker_row(frame, modal, rows) is not None:
                return frame
        if time.monotonic() >= deadline:
            return frame


def opencode_config_allowlist_violations(diff):
    """配置清单差异里**不在白名单**的条目(未声明变化)。"""
    violations = []
    for entry in diff or []:
        path = entry.get("path", "")
        if any(part in path for part in OPENCODE_CONFIG_ALLOWLIST):
            continue
        violations.append(path)
    return violations


def opencode_model_initial_result(target, **extra):
    """OpenCode 模型字段的**未观测初值**条目(生产与测试共用同一份)。

    `current_marker_is_target` 是**三态**:None=未观测到 / True=观测到
    落在目标行 / False=观测到落在别的行。初值必须是 None —— False 的
    语义是「**观测到**矛盾」,拿它当初值会把「没观测到」当矛盾,段级
    重试就永远不可达(2026-11-06 终审 I-2)。

    生产与测试都从这里取初值 ⇒ **测试 entry 与生产同形**,两边不会
    各自漂移出一份「看着像、其实不是」的形状。
    """
    result = {"field": "model", "target": target,
              "anchor": OPENCODE_MODEL_ANCHORS[target],
              "version": "unknown",
              "before": None, "after": None,
              "second_instance_before": None, "second_instance_after": None,
              "second_instance_unchanged": None,
              "fresh_default_status": None, "fresh_default_unchanged": None,
              "focus_row": None, "current_marker_row": None,
              # 三态:None=未观测到 / True=观测到落在目标行 /
              # False=观测到落在别的行。
              "current_marker_is_target": None,
              "config_diff": [], "config_allowlist_violations": [],
              "default_writes": [], "opencode_json_unchanged": None,
              "baseline_entries": 0, "field_effect": "not_proven"}
    result.update(extra)
    return result


def opencode_model_evidence(command, port, roots, target=None, extra_models=0):
    """OpenCode 当前会话模型切换的三实例验收(真实隔离会话)。

    `target` = 目标别名(默认 `mock/live-b`);`extra_models` = 追加到
    隔离 provider 的额外模型条数(用来把目标行挤出**可见区**,从而真正
    走到搜索兜底路径)。

    **不抛异常**:真机实例在重负载下可能自己退出(实测),那属于
    「没观察到」,必须诚实地报 `not_proven` + 原因,而不是让整份 live
    报告崩掉。

    与 Kimi / Codex 同一套判据:
    1. **A 变了**:A 实例的新鲜状态栏模型段读出**目标完整行锚点**;
    2. **B 不变**:**与 A 并发运行**的第二个实例,A 操作前 / 后的模型一致;
    3. **C 默认不变**:全新临时 HOME 的新实例仍是默认模型;
    4. **配置无未声明写入**:稳定基线之后的清单差异只落在白名单内,
       `opencode.json` 逐字未变(没有任何默认模型写入);
    5. **焦点证据**:提交走的是**样式焦点**(唯一 focused-row 背景),
       提交后重开对话框,目标行带**当前模型标记**(`●`)。

    任何一条不成立 → `field_effect` 保持 `not_proven`(不谎报)。
    """
    target = target or OPENCODE_MODEL_TARGET
    result = opencode_model_initial_result(target)
    try:
        return _opencode_model_evidence_once(command, port, roots, result,
                                             extra_models=extra_models)
    except Exception as error:
        # 真机实例中途退出等异常:诚实地报「没观察到」,不崩掉整份报告。
        result["error"] = f"observation_failed: {type(error).__name__}: {error}"[:200]
        result["field_effect"] = "not_proven"
        return result


def _opencode_model_evidence_once(command, port, roots, result, extra_models=0):
    """一轮完整的三实例验收(异常由调用方兜住)。"""
    anchor = OPENCODE_MODEL_ANCHORS[result["target"]]
    default_anchor = OPENCODE_MODEL_ANCHORS[OPENCODE_MODEL_DEFAULT]
    sandbox = Sandbox(owned_tempdir(prefix="kaya-native-opencode-"), roots, port,
                      opencode_extra_models=extra_models)
    proof = sandbox.prove(port)
    if not sandbox.proven:
        result["error"] = "isolation_unproven"
        result["detail"] = proof.get("output", "")[:400]
        return result
    version_capture = sandbox.capture([*command, "--version"], timeout=30)
    output = version_capture.get("output") or ""
    result["version"] = output.strip().splitlines()[0] if output.strip() else "unknown"
    first = sandbox.open_tui(command)
    second = sandbox.open_tui(command)
    baseline = {}
    error = None
    try:
        if not opencode_wait_ready(first):
            error = "instance_a_not_ready"
        elif not opencode_wait_ready(second):
            error = "instance_b_not_ready"
        else:
            # B 在 **A 操作之前**的观测 —— B 与 A 并发运行中。
            result["second_instance_before"] = opencode_read_model(second.current_frame())
            result["before"] = opencode_read_model(first.current_frame())
            # A/B 都稳定之后的 HOME 基线(启动期产物此时已在基线里)。
            baseline = manifest(sandbox.home)
            frame, select_error, select_evidence = opencode_select_model(first, anchor)
            result["selection"] = select_evidence
            if select_error:
                error = select_error
            else:
                result["after"] = opencode_read_model(first.current_frame())
                # B 在 **A 操作之后**的观测 —— 同一个仍在运行的 B。
                result["second_instance_after"] = opencode_read_model(second.current_frame())
                # 重开对话框读当前项标记(焦点行 ≠ 当前标记行的分离证据)。
                reopened = opencode_reopen_picker(first)
                modal = opencode_modal(reopened)
                if modal is None:
                    error = "reopen_modal_not_found"
                else:
                    rows = opencode_modal_rows(reopened, modal)
                    result["focus_row"] = opencode_focused_row(reopened, modal, rows)
                    marker = opencode_current_marker_row(reopened, modal, rows)
                    result["current_marker_row"] = marker
                    target = opencode_target_row(reopened, modal, rows, anchor,
                                                 opencode_search_row(reopened))
                    # 三态:观测到落在目标行 → True;观测到落在**别的**行
                    # → False(真矛盾);**没观测到**(标记行认不出 / 目标行
                    # 认不出)→ None(未观测,不是矛盾)。
                    if marker is None or target is None:
                        result["current_marker_is_target"] = None
                    else:
                        result["current_marker_is_target"] = marker == target
                    session_picker_closed = first.send_key("escape")
                    first.pump(1.0)
                    del session_picker_closed
    finally:
        for session in (first, second):
            if session is not None:
                with contextlib.suppress(Exception):
                    session.close()
    if error:
        result["error"] = error
        return result
    result["second_instance_unchanged"] = tri_state(
        result["second_instance_before"] is not None
        and result["second_instance_after"] is not None
        and result["second_instance_before"] == result["second_instance_after"])
    # C:全新默认 HOME 的新实例 —— 必须仍是**默认模型**。
    fresh = Sandbox(owned_tempdir(prefix="kaya-native-opencode-default-"), roots, port)
    fresh_proof = fresh.prove(port)
    if not fresh.proven:
        result["error"] = "fresh_default_isolation_unproven"
        result["detail"] = fresh_proof.get("output", "")[:400]
        return result
    try:
        fresh_session = fresh.open_tui(command)
        try:
            ready = opencode_wait_ready(fresh_session)
            fresh_model = opencode_read_model(fresh_session.current_frame()) if ready else None
        finally:
            fresh_session.close()
    except Exception as error:
        fresh_model = None
        result["fresh_default_error"] = f"{type(error).__name__}"
    result["fresh_default_status"] = fresh_model
    result["fresh_default_unchanged"] = tri_state(
        fresh_model is not None and default_anchor in fresh_model)
    # 配置:稳定基线之后的差异。
    after_manifest = manifest(sandbox.home)
    result["config_diff"] = config_diff(baseline, after_manifest)
    result["config_allowlist_violations"] = opencode_config_allowlist_violations(
        result["config_diff"])
    result["default_writes"] = [entry.get("path", "") for entry in result["config_diff"]
                                if "opencode.json" in entry.get("path", "")]
    result["opencode_json_unchanged"] = not result["default_writes"]
    result["baseline_entries"] = len(baseline)
    proven = (
        result["after"] is not None
        and anchor in result["after"]
        and result["second_instance_unchanged"] is True
        and result["fresh_default_unchanged"] is True
        and result["current_marker_is_target"]
        and result["opencode_json_unchanged"]
        and not result["config_allowlist_violations"]
    )
    if proven:
        result["field_effect"] = "proven"
    else:
        result["error"] = result.get("error", "evidence_incomplete")
    return result


def opencode_contradiction(result):
    """这一轮里**已观测到的矛盾**(而不是「没观测到」)。

    矛盾 = 观察到了**反向**的事实:
    - 并发的第二实例**变了**;
    - 配置 / 默认值被写了(全局副作用);
    - 目标行或当前项证据对不上(焦点 / `●` 落在了别的行);
    - 状态栏读出的模型**不是**目标锚点。

    「没观测到」(字段为 None)与「实例没就绪 / 异常」**不是**矛盾 ——
    那些是「没看到」,允许重试。
    """
    if result.get("second_instance_unchanged") is False:
        return "second_instance_changed"
    if result.get("fresh_default_unchanged") is False:
        return "fresh_default_changed"
    if result.get("opencode_json_unchanged") is False:
        return "config_written"
    if result.get("config_allowlist_violations"):
        return "undeclared_config_change"
    if result.get("default_writes"):
        return "default_written"
    if result.get("current_marker_is_target") is False:
        return "current_marker_mismatch"
    anchor = result.get("anchor") or ""
    after = result.get("after")
    if after is not None and anchor and anchor not in after:
        return "model_not_applied"
    return None


def opencode_retryable(result):
    """这一轮失败**是否**允许重试。

    只有「没观测到 / 实例没就绪 / 异常」可以重试;**已观测到的矛盾**
    绝不能被下一轮覆盖(否则一次真实矛盾会被一次成功掩盖)。
    """
    if opencode_contradiction(result):
        return False
    error = result.get("error") or ""
    if error.startswith("observation_failed"):
        return True
    if error in ("instance_a_not_ready", "instance_b_not_ready",
                 "fresh_default_isolation_unproven"):
        return True
    # 目标 / 当前项证据没拿到 = 没观测到 ⇒ 可重试。
    if result.get("after") is None:
        return True
    if result.get("current_marker_is_target") is None:
        return True
    if result.get("second_instance_unchanged") is None:
        return True
    if result.get("fresh_default_unchanged") is None:
        return True
    return False


# 搜索兜底路径的**真机**目标:追加 12 个模型后,目标行会滚出可见区,
# 于是必须走对话框自带的 `Search` 框。
OPENCODE_SEARCH_EXTRA_MODELS = 12
OPENCODE_SEARCH_TARGET = "mock/live-m9"


def opencode_model_search_evidence(command, port, roots):
    """搜索兜底路径的**真机**三实例验收(目标**不在可见区**)。

    与相对导航同一套判据,外加四条搜索专属断言:
    1. 目标在打开对话框时**不在可见区**(否则就用不到搜索);
    2. 输入**真的落在搜索框里**(搜索框那一行显示的就是过滤词);
    3. 过滤后目标行**唯一**(搜索框那一行的回显被排除在外);
    4. 焦点落在目标行上 —— 且**只改 A**(并发 B 不变、全新 C 仍是默认、
       `opencode.json` 逐字未变)。
    """
    result = opencode_model_initial_result(
        OPENCODE_SEARCH_TARGET,
        selection={}, search_used=None, search_input_landed=None,
        search_echo_excluded=None, target_visible_before_search=None)
    try:
        result = _opencode_model_evidence_once(
            command, port, roots, result,
            extra_models=OPENCODE_SEARCH_EXTRA_MODELS)
    except Exception as error:
        result["error"] = f"observation_failed: {type(error).__name__}: {error}"[:200]
        result["field_effect"] = "not_proven"
        return result
    selection = result.get("selection") or {}
    result["search_used"] = selection.get("search_used")
    result["search_input_landed"] = selection.get("search_input_landed")
    result["search_echo_excluded"] = selection.get("search_echo_excluded")
    result["target_visible_before_search"] = selection.get("target_visible_before_search")
    # 搜索路径的四条专属断言 —— 任何一条不成立都不是 proven。
    if result.get("field_effect") == "proven":
        if not (result["search_used"] is True
                and result["search_input_landed"] is True
                and result["search_echo_excluded"] is True
                and result["target_visible_before_search"] is False):
            result["field_effect"] = "not_proven"
            result["error"] = "search_evidence_incomplete"
    return result


def opencode_model_search_section(command, port, roots):
    """搜索兜底路径的字段段(报告结构与主段同款)。"""
    entry = opencode_model_search_evidence(command, port, roots)
    proven = (entry.get("field_effect") == "proven"
              and not opencode_contradiction(entry))
    return {"targets": [entry], "field_effect": "proven" if proven else "not_proven"}


def opencode_model_section(command, port, roots):
    """OpenCode 模型字段段(报告结构与 Kimi / Codex 同款)。

    真机实例在重负载下可能自己退出(实测)—— 那一轮属于「没观测到」,
    可以**重试一次**。但**已观测到的矛盾**(并发实例变了 / 配置被写了 /
    目标或当前项证据对不上)**不重试**,而且**任何一轮的矛盾都会阻止
    proven** —— 第二轮的成功不能掩盖第一轮的真实矛盾。
    """
    attempts = []
    entry = opencode_model_evidence(command, port, roots)
    attempts.append(entry)
    if entry.get("field_effect") != "proven" and opencode_retryable(entry):
        retry = opencode_model_evidence(command, port, roots)
        attempts.append(retry)
        # 保留**第一次**那一轮的事实(它带着矛盾 / 未观测的现场);
        # 第二轮只在「没有矛盾」时才顶上。
        if retry.get("field_effect") == "proven" and not any(
                opencode_contradiction(item) for item in attempts):
            entry = retry
    contradictions = [opencode_contradiction(item) for item in attempts]
    entry = dict(entry)
    entry["attempts"] = [
        {"field_effect": item.get("field_effect"),
         "error": item.get("error"),
         "contradiction": opencode_contradiction(item),
         "second_instance_unchanged": item.get("second_instance_unchanged"),
         "fresh_default_unchanged": item.get("fresh_default_unchanged"),
         "current_marker_is_target": item.get("current_marker_is_target"),
         "opencode_json_unchanged": item.get("opencode_json_unchanged")}
        for item in attempts]
    entry["contradictions"] = [item for item in contradictions if item]
    proven = (entry.get("field_effect") == "proven" and not entry["contradictions"])
    return {"targets": [entry], "field_effect": "proven" if proven else "not_proven"}


def codex_model_evidence(command, port, roots):
    """Codex 当前会话模型切换的三实例验收（真实隔离会话）。

    与 Kimi 同一套判据：
    1. **A 变了**：A 实例的新鲜 `/status` 读出目标别名；
    2. **B 不变**：**与 A 并发运行**的第二个实例，在 A 操作之前 / 之后
       读到的模型一致（先后起停证明不了 session-only）；
    3. **C 默认不变**：全新临时 HOME 的新实例仍是默认别名；
    4. **配置无未声明写入**：A/B 都稳定之后的 HOME 基线 → 操作后的差异
       只落在白名单内，且 `config.toml` 逐字未变、没有任何默认模型写入；
    5. **codex 自己说这是会话级**：转写里出现 `for this session only`。

    任何一条不成立 → 该目标的 `field_effect` 保持 `not_proven`（不谎报）。
    """
    entries = [_codex_model_target(command, port, roots)]
    proven = bool(entries) and all(entry.get("field_effect") == "proven" for entry in entries)
    return {"targets": entries, "field_effect": "proven" if proven else "not_proven"}


def _codex_model_target(command, port, roots):
    """Codex 模型字段的四段验收（A / **并发** B / C / 配置）。"""
    result = {"field": "model", "target": CODEX_MODEL_TARGET, "version": "unknown",
              "before": None, "after": None,
              "second_instance_before": None, "second_instance_after": None,
              "second_instance_unchanged": None,
              "fresh_default_status": None, "fresh_default_unchanged": None,
              "session_only_notice": None, "model_change_notice": None,
              "picker_row": None, "picker_anchor_present": False,
              "picker_current_present": False, "picker_row_is_new": False,
              "config_diff": [], "config_allowlist_violations": [],
              "default_writes": [], "config_toml_unchanged": None,
              "baseline_entries": 0,
              "field_effect": "not_proven"}
    sandbox = Sandbox(owned_tempdir(prefix="kaya-native-codex-"), roots, port)
    proof = sandbox.prove(port)
    if not sandbox.proven:
        result["error"] = "isolation_unproven"
        result["detail"] = proof.get("output", "")[:400]
        return result
    try:
        sandbox.prepare_codex(command)
    except Exception as error:
        # 目录生成失败(CLI 换了 catalog schema 等)→ 字段级未证明,
        # **不**让整份 live 报告崩掉(其它 agent 的证据仍要出)。
        result["error"] = f"catalog_unavailable: {type(error).__name__}"
        return result
    version_capture = sandbox.capture([*command, "--version"], timeout=30)
    output = version_capture.get("output") or ""
    result["version"] = output.strip().splitlines()[0] if output.strip() else "unknown"
    first = sandbox.open_tui(command)
    second = sandbox.open_tui(command)
    baseline = {}
    error = None
    try:
        if not _codex_ready(first):
            error = "instance_a_not_ready"
        elif not _codex_ready(second):
            error = "instance_b_not_ready"
        else:
            # B 在 **A 操作之前**的观测 —— B 与 A 并发运行中。
            result["second_instance_before"] = codex_read_model(second)
            result["before"] = codex_read_model(first)
            # A/B 都稳定之后的 HOME 基线（启动期产物此时已在基线里）。
            baseline = manifest(sandbox.home)
            notice, error = codex_apply_model(first, CODEX_MODEL_TARGET)
            result["model_change_notice"] = notice
            if notice and CODEX_SESSION_ONLY_MARK in notice:
                result["session_only_notice"] = True
            result["after"] = codex_read_model(first)
            # B 在 **A 操作之后**的观测 —— 同一个仍在运行的 B。
            result["second_instance_after"] = codex_read_model(second)
            # picker 兜底的真实帧证据:目标行必须带**完整行锚点**与当前标记
            # (实测形态:`› 2. <锚点> (current)  <锚点> (via Kaya)`)。
            row, has_current, is_new = codex_picker_row(
                first, CODEX_MODEL_ANCHORS[CODEX_MODEL_TARGET])
            result["picker_row"] = row
            result["picker_anchor_present"] = row is not None
            result["picker_current_present"] = has_current
            result["picker_row_is_new"] = is_new
    finally:
        for session in (first, second):
            if session is not None:
                with contextlib.suppress(Exception):
                    session.close()
    if error:
        result["error"] = error
        return result
    result["second_instance_unchanged"] = tri_state(
        result["second_instance_before"] is not None
        and result["second_instance_after"] is not None
        and result["second_instance_before"] == result["second_instance_after"])
    # C：全新默认 HOME 的新实例 —— 必须是**默认别名**。
    fresh = Sandbox(owned_tempdir(prefix="kaya-native-codex-default-"), roots, port)
    fresh_proof = fresh.prove(port)
    if not fresh.proven:
        result["error"] = "fresh_default_isolation_unproven"
        return result
    try:
        fresh.prepare_codex(command)
    except Exception as error:
        result["error"] = f"fresh_default_catalog_unavailable: {type(error).__name__}"
        return result
    default = fresh.open_tui(command)
    try:
        if not _codex_ready(default):
            result["error"] = "fresh_default_not_ready"
            return result
        default_status = codex_read_model(default)
    finally:
        with contextlib.suppress(Exception):
            default.close()
    result["fresh_default_status"] = default_status
    result["fresh_default_unchanged"] = tri_state(
        default_status == result["before"] if default_status is not None else None)
    # 配置：基线 → 操作后的清单差异；只允许白名单内的运行态产物。
    after_manifest = manifest(sandbox.home)
    result["baseline_entries"] = len(baseline)
    result["config_diff"] = config_diff(baseline, after_manifest)
    result["config_allowlist_violations"] = codex_config_allowlist_violations(result["config_diff"])
    result["default_writes"] = codex_default_writes(
        sandbox.home, [entry["path"] for entry in result["config_diff"]])
    result["config_toml_unchanged"] = tri_state(
        baseline.get(".codex/config.toml") is not None
        and baseline.get(".codex/config.toml") == after_manifest.get(".codex/config.toml"))
    proven = (
        result["after"] == CODEX_MODEL_TARGET
        and result["second_instance_unchanged"] is True
        and result["fresh_default_unchanged"] is True
        # 全新实例必须落在目录声明的**默认别名**上。
        and result["fresh_default_status"] == CODEX_MODEL_DEFAULT
        and result["config_toml_unchanged"] is True
        and not result["config_allowlist_violations"]
        and not result["default_writes"]
        and result["session_only_notice"] is True
        # picker 兜底也必须有真实帧证据:目标行带完整锚点与当前标记,
        # 且这一行是**本次新产生**的。
        and result["picker_anchor_present"]
        and result["picker_current_present"]
        and result["picker_row_is_new"]
    )
    if proven:
        result["field_effect"] = "proven"
    else:
        result["error"] = result.get("error", "evidence_incomplete")
    return result


def codex_supported_levels(command, port, roots):
    """donor 暴露的 reasoning 档位（`supported_reasoning_levels`）。

    实测形态（codex-cli 0.166.0 / `gpt-5.5` donor）是**对象**列表：

    ```json
    [{"effort": "low", "description": "..."}, {"effort": "medium", ...}, ...]
    ```

    → 取每项的 `effort`。这就是**当前模型目录能力**暴露的档位全集 ——
    live 验收必须**逐个**覆盖它（闭集里另外的原生档位当前模型不支持，
    codex 会直接拒）。
    """
    sandbox = Sandbox(owned_tempdir(prefix="kaya-native-codex-levels-"), roots, port)
    if not sandbox.prove(port):
        return []
    try:
        sandbox.prepare_codex(command)
        donor = codex_catalog_donor(sandbox, command)
    except Exception:
        return []
    return codex_levels_from_donor(donor)


def codex_levels_from_donor(donor):
    """donor 条目 → 档位名列表（纯函数，便于单测）。

    实测 `supported_reasoning_levels` 是**对象**列表
    （`[{"effort": "low", "description": ...}, ...]`）—— 也兼容纯字符串列表。
    """
    levels = (donor or {}).get("supported_reasoning_levels") or []
    out = []
    for level in levels:
        value = level.get("effort") if isinstance(level, dict) else level
        if value:
            out.append(str(value))
    return out


def codex_thinking_evidence(command, port, roots):
    """Codex 当前会话思考强度的三实例验收（真实隔离会话）。

    对 donor 暴露的**每一个**档位各做一遍四段验收 —— 与模型字段同一套
    判据，但**多两条**：**模型必须没变**（思考档位只改 effort），以及
    **「已是当前值」的档位也要有可靠的新鲜证据**。

    1. **A 是目标档位**：A 实例的新鲜 `/status`（**新渲染**的块）读出目标
       档位，且模型锚点不变；
    2. **B 不变**：**与 A 并发运行**的第二个实例，在 A 操作之前 / 之后
       读到的档位一致（先后起停证明不了 session-only）；
    3. **C 默认不变**：全新临时 HOME 的新实例仍是默认档位；
    4. **配置无未声明写入**：A/B 都稳定之后的 HOME 基线 → 操作后的差异
       只落在白名单内，`config.toml` 逐字未变、没有任何默认档位写入；
    5. **codex 自己说这是会话级**：转写里出现 `for this session only`
       （实测：档位本来就是当前值时 codex **也**写这条转写）。

    任何一条不成立 → **该档位**的 `field_effect` 保持 `not_proven`
    （不谎报整段，也不谎报单个档位）。
    """
    levels = codex_supported_levels(command, port, roots)
    entries = []
    for level in levels:
        entry = None
        for attempt in range(1, 4):
            candidate = _codex_thinking_target(command, port, roots, level)
            candidate["attempts"] = attempt
            entry = candidate
            if candidate.get("field_effect") == "proven":
                break
            if not _codex_thinking_retryable(candidate):
                break
        entries.append(entry)
    proven = bool(entries) and all(entry.get("field_effect") == "proven" for entry in entries)
    return {"targets": entries, "supported_levels": levels,
            "field_effect": "proven" if proven else "not_proven"}


def _codex_thinking_retryable(result):
    """这次失败是「没观测到」还是「观测到了矛盾」。

    - **没观测到**（实例中途退出 / 首屏没出来 / 状态块读不到）→ 重跑
      这一档：真机套件常与其它负载同机跑，codex 实例会被挤掉 —— 那不是
      结论，只是这一次没测成；
    - **观测到了矛盾**（档位不是目标 / 模型变了 / 并发 B 变了 / 全新
      默认变了 / 配置有未声明写入）→ **不重跑**：那是真实结论，重跑只会
      把真结论洗掉。

    判据只看**明确矛盾**（`False`）：三态里的 `None`（未知）一律**可重试**
    —— 「没观测到」不是结论。
    """
    if result.get("after") is not None and result.get("after") != result.get("target"):
        return False
    # `is False`（而不是 `not ...`）：未知(None)不是矛盾 → 可重试。
    if result.get("model_unchanged") is False:
        return False
    if result.get("second_instance_unchanged") is False:
        return False
    if result.get("fresh_default_unchanged") is False:
        return False
    if result.get("config_allowlist_violations"):
        return False
    if result.get("default_writes"):
        return False
    return True


def _codex_thinking_target(command, port, roots, target):
    """Codex 思考档位字段的四段验收（A / **并发** B / C / 配置）。"""
    result = {"field": "thinking", "target": target, "version": "unknown",
              "before": None, "after": None, "changed": None,
              "before_model": None, "after_model": None, "model_unchanged": None,
              "second_instance_before": None, "second_instance_after": None,
              "second_instance_unchanged": None,
              "fresh_default_status": None, "fresh_default_unchanged": None,
              "session_only_notice": None, "effort_change_notice": None,
              "config_diff": [], "config_allowlist_violations": [],
              "default_writes": [], "config_toml_unchanged": None,
              "baseline_entries": 0,
              "field_effect": "not_proven"}
    sandbox = Sandbox(owned_tempdir(prefix="kaya-native-codex-effort-"), roots, port)
    proof = sandbox.prove(port)
    if not sandbox.proven:
        result["error"] = "isolation_unproven"
        result["detail"] = proof.get("output", "")[:400]
        return result
    try:
        sandbox.prepare_codex(command)
    except Exception as error:
        result["error"] = f"catalog_unavailable: {type(error).__name__}"
        return result
    version_capture = sandbox.capture([*command, "--version"], timeout=30)
    output = version_capture.get("output") or ""
    result["version"] = output.strip().splitlines()[0] if output.strip() else "unknown"
    first = sandbox.open_tui(command)
    second = sandbox.open_tui(command)
    baseline = {}
    error = None
    try:
        if not _codex_ready(first):
            error = "instance_a_not_ready"
        elif not _codex_ready(second):
            error = "instance_b_not_ready"
        else:
            # B 在 **A 操作之前**的观测 —— B 与 A 并发运行中。
            second_before = codex_observation(second)
            result["second_instance_before"] = (
                second_before["reasoning"] if second_before else None)
            before = codex_observation(first)
            result["before"] = before["reasoning"] if before else None
            result["before_model"] = before["model"] if before else None
            # A/B 都稳定之后的 HOME 基线（启动期产物此时已在基线里）。
            baseline = manifest(sandbox.home)
            notice, error = codex_apply_effort(first, target)
            result["effort_change_notice"] = notice
            if notice and CODEX_SESSION_ONLY_MARK in notice:
                result["session_only_notice"] = True
            after = codex_observation(first)
            result["after"] = after["reasoning"] if after else None
            result["after_model"] = after["model"] if after else None
            # 「目标档位本来就是当前值」时没有可观测的改动 —— 记下来,
            # 由 `proven` 判据区分(转写仍然必须出现)。
            result["changed"] = tri_state(
                result["before"] is not None
                and result["after"] is not None
                and result["before"] != result["after"])
            # B 在 **A 操作之后**的观测 —— 同一个仍在运行的 B。
            second_after = codex_observation(second)
            result["second_instance_after"] = (
                second_after["reasoning"] if second_after else None)
    finally:
        for session in (first, second):
            if session is not None:
                with contextlib.suppress(Exception):
                    session.close()
    if error:
        result["error"] = error
        return result
    result["model_unchanged"] = tri_state(codex_model_unchanged(
        result["before_model"], result["after_model"]))
    result["second_instance_unchanged"] = tri_state(codex_second_instance_unchanged(
        result["second_instance_before"], result["second_instance_after"]))
    # C：全新默认 HOME 的新实例 —— 必须仍是**默认档位**。
    fresh = Sandbox(owned_tempdir(prefix="kaya-native-codex-effort-default-"), roots, port)
    fresh.prove(port)
    if not fresh.proven:
        result["error"] = "fresh_default_isolation_unproven"
        return result
    try:
        fresh.prepare_codex(command)
    except Exception as error:
        result["error"] = f"fresh_default_catalog_unavailable: {type(error).__name__}"
        return result
    default = fresh.open_tui(command)
    try:
        if not _codex_ready(default):
            result["error"] = "fresh_default_not_ready"
            return result
        default_observation = codex_observation(default)
    finally:
        with contextlib.suppress(Exception):
            default.close()
    result["fresh_default_status"] = (
        default_observation["reasoning"] if default_observation else None)
    result["fresh_default_unchanged"] = tri_state(codex_fresh_default_unchanged(
        default_observation, result["before"], result["before_model"]))
    # 配置：基线 → 操作后的清单差异；只允许白名单内的运行态产物。
    after_manifest = manifest(sandbox.home)
    result["baseline_entries"] = len(baseline)
    result["config_diff"] = config_diff(baseline, after_manifest)
    result["config_allowlist_violations"] = codex_config_allowlist_violations(result["config_diff"])
    result["default_writes"] = codex_default_writes(
        sandbox.home, [entry["path"] for entry in result["config_diff"]])
    result["config_toml_unchanged"] = tri_state(
        baseline.get(".codex/config.toml") is not None
        and baseline.get(".codex/config.toml") == after_manifest.get(".codex/config.toml"))
    proven = (
        # A 是目标档位（证据来自**新渲染**的 `/status` 块）。
        result["after"] == target
        # 起点读到了（观测得到当前档位）。
        and result["before"] is not None
        # **模型没变**。
        and result["model_unchanged"] is True
        # 并发 B 不变。
        and result["second_instance_unchanged"] is True
        # 全新默认实例仍是默认档位。
        and result["fresh_default_unchanged"] is True
        # 配置无未声明写入、无默认档位写入。
        and result["config_toml_unchanged"] is True
        and not result["config_allowlist_violations"]
        and not result["default_writes"]
        # codex 自己说这是会话级。
        and result["session_only_notice"] is True
    )
    if proven:
        result["field_effect"] = "proven"
    else:
        result["error"] = result.get("error", "evidence_incomplete")
    return result


def _codex_ready(session, timeout=180):
    """把隔离里的 codex 拉到可操作状态（首屏画完、输入框就绪）。

    进程已经退出 → 立刻失败（不空等满时限）:真机套件常与其它负载同机
    跑，codex 实例会被挤掉 —— 那是环境问题，不是结论。
    """
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if session.proc.poll() is not None:
            return False
        frame = session.read_frame(timeout=2)
        if "Ask Codex to do anything" in frame.text:
            return True
    return False


def codex_permission_evidence(command, port, roots):
    """Codex 当前会话 Permission 的三实例验收（真实隔离会话）。

    对闭集里的**每一个** preset（`auto` / `read only`）各做一遍四段验收，
    提交使用 thread-scoped 直参，不用会写全局 reviewer 的旧 picker；
    并在 A 实例上额外做**往返**（auto → read only → auto）：

    1. **A 改了**：A 实例的新鲜 `/status` 读出目标 preset 的权限值；
    2. **B 不变**：**与 A 并发运行**的第二个实例，在 A 操作之前 / 之后
       读到的权限值一致（先后起停证明不了 session-only）；
    3. **C 默认不变**：全新临时 HOME 的新实例仍是默认权限值；
    4. **配置无未声明写入**：A/B 都稳定之后的 HOME 基线 → 操作后的差异
       只落在白名单内，`config.toml` 逐字未变、没有任何默认权限写入；
    5. **picker 当前项**：重开 `/permissions` 时目标行带 `(current)`。

    任何一条不成立 → 该 preset 的 `field_effect` 保持 `not_proven`
    （不谎报整段，也不谎报单个 preset）。
    """
    entries = []
    for target, label, expected in CODEX_PERMISSION_PRESETS:
        entry = None
        for attempt in range(1, 4):
            candidate = _codex_permission_target(command, port, roots, target, label, expected)
            candidate["attempts"] = attempt
            entry = candidate
            if candidate.get("field_effect") == "proven":
                break
            if not _codex_permission_retryable(candidate):
                break
        entries.append(entry)
    proven = bool(entries) and all(entry.get("field_effect") == "proven" for entry in entries)
    return {"targets": entries,
            "presets": [target for target, _label, _expected in CODEX_PERMISSION_PRESETS],
            "field_effect": "proven" if proven else "not_proven"}


def _codex_permission_retryable(result):
    """这次失败是「没观测到」还是「观测到了矛盾」。

    - **没观测到**（实例中途退出 / 首屏没出来 / 状态块读不到 / 目标行还
      没渲染出来）→ 重跑这一档：真机套件常与其它负载同机跑，codex 实例会
      被挤掉 —— 那不是结论，只是这一次没测成；
    - **观测到了矛盾**（读到的权限值不是目标 / 往返的某一段不是期望值 /
      并发 B 变了 / 全新默认变了 / **`config.toml` 被改写** / 目标行找到了
      却没有当前标记 / 配置有未声明写入）→ **不重跑**：那是真实结论，重跑
      只会把真结论洗掉 —— 尤其**全局写入**绝不能被第二次运行抹平。

    判据只看**明确矛盾**（`False` / 具体值不符）：三态里的 `None`（未知）
    一律**可重试** —— 「没观测到」不是结论。
    """
    expected = result.get("expected")
    # 观测到的权限值不是目标 → 矛盾。
    if result.get("after") is not None and expected is not None \
            and result.get("after") != expected:
        return False
    # 往返的每一段都必须落在各自的期望值上（第一段是**另一个** preset，
    # 第二段回到目标）。
    round_trip = result.get("round_trip") or []
    if len(round_trip) > 2:
        return False
    if len(round_trip) >= 1:
        other = _codex_permission_other_expected(result.get("picker_label"))
        if round_trip[0] is not None and other is not None and round_trip[0] != other:
            return False
    if len(round_trip) >= 2:
        if round_trip[1] is not None and expected is not None and round_trip[1] != expected:
            return False
    # 并发 B / 全新默认 → 矛盾。
    if result.get("second_instance_unchanged") is False:
        return False
    if result.get("fresh_default_unchanged") is False:
        return False
    # **全局写入**：`config.toml` 被改写 → 矛盾(绝不能被第二次运行洗掉)。
    if result.get("config_toml_unchanged") is False:
        return False
    # 目标行**找到了**却没有当前标记 → 矛盾(那一行确实不是当前项)。
    if result.get("picker_row") is not None and not result.get("picker_current_present"):
        return False
    # 未声明的写入 / 默认模型 / 默认档位 / 默认权限写入 → 矛盾。
    if result.get("config_allowlist_violations"):
        return False
    if result.get("default_writes"):
        return False
    if result.get("permission_default_writes"):
        return False
    return True


def _codex_permission_other_expected(label):
    """闭集里**另一个** preset 的 `/status` 期望值（None = 未知标签）。"""
    if not label:
        return None
    _other_label, other_expected = _codex_permission_other(label)
    return other_expected or None


def _codex_permission_target(command, port, roots, target, label, expected):
    """Codex Permission 字段的四段验收（A / **并发** B / C / 配置）+ 往返。"""
    result = {"field": "permission", "target": target, "picker_label": label,
              "expected": expected,
              "version": "unknown",
              "before": None, "after": None,
              "round_trip": [],
              "second_instance_before": None, "second_instance_after": None,
              "second_instance_unchanged": None,
              "fresh_default_status": None, "fresh_default_unchanged": None,
              "picker_row": None, "picker_current_present": False,
              "config_diff": [], "config_allowlist_violations": [],
              "default_writes": [], "permission_default_writes": [],
              "config_toml_unchanged": None,
              "baseline_entries": 0,
              "field_effect": "not_proven"}
    sandbox = Sandbox(owned_tempdir(prefix="kaya-native-codex-permission-"), roots, port)
    proof = sandbox.prove(port)
    if not sandbox.proven:
        result["error"] = "isolation_unproven"
        result["detail"] = proof.get("output", "")[:400]
        return result
    try:
        sandbox.prepare_codex(command)
    except Exception as error:
        result["error"] = f"catalog_unavailable: {type(error).__name__}"
        return result
    version_capture = sandbox.capture([*command, "--version"], timeout=30)
    output = version_capture.get("output") or ""
    result["version"] = output.strip().splitlines()[0] if output.strip() else "unknown"
    first = sandbox.open_tui(command)
    second = sandbox.open_tui(command)
    baseline = {}
    error = None
    try:
        if not _codex_ready(first):
            error = "instance_a_not_ready"
        elif not _codex_ready(second):
            error = "instance_b_not_ready"
        else:
            # B 在 **A 操作之前**的观测 —— B 与 A 并发运行中。
            result["second_instance_before"] = codex_read_permission(second)
            result["before"] = codex_read_permission(first)
            # A/B 都稳定之后的 HOME 基线（启动期产物此时已在基线里）。
            baseline = manifest(sandbox.home)
            submitted, error = codex_apply_permission(first, label)
            if error:
                result["error"] = error
            else:
                result["after"] = codex_read_permission(first)
            # **往返**：切到另一个 preset，再切回目标 —— 每一段都要拿到
            # 新鲜证据（读的是新渲染的 `/status` 块）。
            other_label, other_expected = _codex_permission_other(label)
            if not error:
                _submitted, error = codex_apply_permission(first, other_label)
                if error:
                    result["error"] = error
                else:
                    result["round_trip"].append(codex_read_permission(first))
            if not error:
                _submitted, error = codex_apply_permission(first, label)
                if error:
                    result["error"] = error
                else:
                    result["round_trip"].append(codex_read_permission(first))
            # picker 当前项证据：目标行必须带 `(current)`。
            row, has_current = codex_permission_picker_row(first, label)
            result["picker_row"] = row
            result["picker_current_present"] = has_current
            # B 在 **A 操作之后**的观测 —— 同一个仍在运行的 B。
            result["second_instance_after"] = codex_read_permission(second)
    finally:
        for session in (first, second):
            if session is not None:
                with contextlib.suppress(Exception):
                    session.close()
    if error:
        result["error"] = error
        return result
    result["second_instance_unchanged"] = tri_state(codex_second_instance_unchanged(
        result["second_instance_before"], result["second_instance_after"]))
    # C：全新默认 HOME 的新实例 —— 必须仍是**默认权限**。
    fresh = Sandbox(owned_tempdir(prefix="kaya-native-codex-permission-default-"), roots, port)
    fresh.prove(port)
    if not fresh.proven:
        result["error"] = "fresh_default_isolation_unproven"
        return result
    try:
        fresh.prepare_codex(command)
    except Exception as error:
        result["error"] = f"fresh_default_catalog_unavailable: {type(error).__name__}"
        return result
    default = fresh.open_tui(command)
    try:
        if not _codex_ready(default):
            result["error"] = "fresh_default_not_ready"
            return result
        default_status = codex_read_permission(default)
    finally:
        with contextlib.suppress(Exception):
            default.close()
    result["fresh_default_status"] = default_status
    result["fresh_default_unchanged"] = tri_state(
        default_status is not None
        and result["before"] is not None
        and default_status == result["before"])
    # 配置：基线 → 操作后的清单差异；只允许白名单内的运行态产物。
    after_manifest = manifest(sandbox.home)
    result["baseline_entries"] = len(baseline)
    result["config_diff"] = config_diff(baseline, after_manifest)
    result["config_allowlist_violations"] = codex_config_allowlist_violations(result["config_diff"])
    changed = [entry["path"] for entry in result["config_diff"]]
    result["default_writes"] = codex_default_writes(sandbox.home, changed)
    result["permission_default_writes"] = codex_permission_default_writes(sandbox.home, changed)
    result["config_toml_unchanged"] = tri_state(
        baseline.get(".codex/config.toml") is not None
        and baseline.get(".codex/config.toml") == after_manifest.get(".codex/config.toml"))
    other_expected = _codex_permission_other(label)[1]
    proven = (
        # A 是目标 preset（证据来自**新渲染**的 `/status` 块）。
        result["after"] == expected
        # 起点读到了。
        and result["before"] is not None
        # **往返**：另一段与回到目标都读出各自的期望值。
        and result["round_trip"] == [other_expected, expected]
        # 并发 B 不变。
        and result["second_instance_unchanged"] is True
        # 全新默认实例仍是默认权限。
        and result["fresh_default_unchanged"] is True
        # 配置无未声明写入、无默认权限写入。
        and result["config_toml_unchanged"] is True
        and not result["config_allowlist_violations"]
        and not result["default_writes"]
        and not result["permission_default_writes"]
        # picker 当前项证据。
        and result["picker_current_present"]
    )
    if proven:
        result["field_effect"] = "proven"
    else:
        result["error"] = result.get("error", "evidence_incomplete")
    return result


def _codex_permission_other(label):
    """闭集里的**另一个** preset（用于往返）。"""
    for target, other_label, other_expected in CODEX_PERMISSION_PRESETS:
        if other_label != label:
            return other_label, other_expected
    return label, ""


def opencode_thinking_observation(session):
    """新鲜状态栏中的模型与 variant；variant 缺失不冒充已知当前值。"""
    frame = session.current_frame()
    lines = frame.text.splitlines()
    thinking = None
    for index, line in enumerate(lines[:-1]):
        if "Build ·" not in line and "Plan ·" not in line:
            continue
        if not lines[index + 1].lstrip().startswith("╹▀"):
            continue
        parts = line.split("·")
        if len(parts) > 2 and parts[2].strip():
            thinking = parts[2].strip()
    return {"model": opencode_read_model(frame), "thinking": thinking}


def _opencode_thinking_start(sandbox, command):
    """进入默认模型的真实会话，建立与生产一致的当前模型上下文。"""
    session = sandbox.open_tui(command)
    try:
        if not opencode_wait_ready(session):
            raise RuntimeError("instance_not_ready")
        anchor = OPENCODE_MODEL_ANCHORS[OPENCODE_MODEL_DEFAULT]
        _frame, error, _evidence = opencode_select_model(session, anchor)
        if error:
            raise RuntimeError(error)
        # 1.19.5 的模型/variant 后续帧尚未沉降时，Ctrl+T 会落在旧弹层。
        session.send_key("enter")
        session.pump(2)
        observed = opencode_thinking_observation(session)
        if not observed["model"] or anchor not in observed["model"]:
            raise RuntimeError("default_model_not_observed")
        return session, None
    except Exception as error:
        session.close()
        return None, str(error)


def opencode_apply_thinking(session, variants, target, max_steps=16):
    """与生产适配器同口径：未知初值先证明首项，再有界循环并逐键读回。"""
    transitions = [opencode_thinking_observation(session)["thinking"]]
    current = transitions[0]
    if current is None:
        if not variants or target not in variants:
            return transitions, "current_model_variants_unavailable"
        expected = variants[0]
        session.send_key("ctrl+t")
        session.pump(1.5)
        current = opencode_thinking_observation(session)["thinking"]
        transitions.append(current)
        if current != expected:
            return transitions, "first_variant_mismatch"
    initial = current
    for _ in range(max_steps):
        if current == target:
            return transitions, None
        session.send_key("ctrl+t")
        session.pump(1.5)
        current = opencode_thinking_observation(session)["thinking"]
        transitions.append(current)
        if current == initial:
            return transitions, "target_not_reachable"
    return transitions, "step_budget_exhausted"


def _opencode_thinking_variants(sandbox, model_key):
    path = sandbox.home / ".config/opencode/opencode.json"
    payload = json.loads(path.read_text())
    model = payload["provider"]["mock"]["models"][model_key]
    return list(model.get("variants", {}))


def opencode_thinking_evidence(command, port, roots):
    """OpenCode 未选择与换模型后的 variant 三实例 session-only 验收。"""
    result = {"field_effect": "not_proven", "errors": [], "version": "unknown"}
    try:
        return _opencode_thinking_evidence_once(command, port, roots, result)
    except Exception as error:
        result["errors"].append(f"observation_failed: {type(error).__name__}: {error}"[:240])
        return result


def _opencode_thinking_evidence_once(command, port, roots, result):
    sandbox = Sandbox(owned_tempdir(prefix="kaya-native-opencode-thinking-"), roots, port)
    proof = sandbox.prove(port)
    if not sandbox.proven:
        result["errors"].append("isolation_unproven")
        result["detail"] = proof.get("output", "")[:400]
        return result
    version = sandbox.capture([*command, "--version"], timeout=30)
    output = version.get("output") or ""
    result["version"] = output.strip().splitlines()[0] if output.strip() else "unknown"
    first, error = _opencode_thinking_start(sandbox, command)
    second, second_error = _opencode_thinking_start(sandbox, command)
    if error or second_error:
        result["errors"].extend([error, second_error])
        return result
    baseline = {}
    try:
        baseline = manifest(sandbox.home)
        result["before"] = opencode_thinking_observation(first)
        result["second_instance_before"] = opencode_thinking_observation(second)
        variants = _opencode_thinking_variants(sandbox, "live-a")
        result["transitions"], error = opencode_apply_thinking(first, variants, "xhigh")
        if error:
            result["errors"].append(error)
        result["after_first_model"] = opencode_thinking_observation(first)
        _frame, model_error, _evidence = opencode_select_model(
            first, OPENCODE_MODEL_ANCHORS["mock/live-b"])
        if model_error:
            result["errors"].append(model_error)
            return result
        first.send_key("enter")
        first.pump(2)
        result["before_second_model"] = opencode_thinking_observation(first)
        variants = _opencode_thinking_variants(sandbox, "live-b")
        result["second_model_transitions"], error = opencode_apply_thinking(first, variants, "low")
        if error:
            result["errors"].append(error)
        result["after_second_model"] = opencode_thinking_observation(first)
        result["second_instance_after"] = opencode_thinking_observation(second)
    finally:
        first.close()
        second.close()
    if result["errors"]:
        return result
    # 配置新增 variants 后，同一 HOME 的新会话也必须保持原生未选择初值。
    same_home, error = _opencode_thinking_start(sandbox, command)
    if error:
        result["errors"].append(error)
        return result
    result["same_home_new_default"] = opencode_thinking_observation(same_home)
    same_home.close()
    fresh = Sandbox(owned_tempdir(prefix="kaya-native-opencode-thinking-default-"), roots, port)
    fresh.prove(port)
    if not fresh.proven:
        result["errors"].append("fresh_default_isolation_unproven")
        return result
    third, error = _opencode_thinking_start(fresh, command)
    if error:
        result["errors"].append(error)
        return result
    result["fresh_default"] = opencode_thinking_observation(third)
    third.close()
    after = manifest(sandbox.home)
    result["config_diff"] = config_diff(baseline, after)
    result["config_allowlist_violations"] = opencode_config_allowlist_violations(
        result["config_diff"])
    result["opencode_json_unchanged"] = (
        baseline.get(".config/opencode/opencode.json")
        == after.get(".config/opencode/opencode.json"))
    result["second_instance_unchanged"] = (
        result["second_instance_before"] == result["second_instance_after"])
    default_anchor = OPENCODE_MODEL_ANCHORS[OPENCODE_MODEL_DEFAULT]
    result["fresh_default_unchanged"] = (
        result["fresh_default"]["thinking"] is None
        and result["before"]["thinking"] is None
        and result["fresh_default"]["model"]
        and default_anchor in result["fresh_default"]["model"])
    # OpenCode 会在同 HOME 按 model.json 恢复该模型最近的 variant；
    # 这是原生运行态记忆，不是全局默认配置，也不是 fresh HOME 的默认值。
    result["same_home_new_default_restores_last_variant"] = (
        result["same_home_new_default"]["thinking"] == "xhigh"
        and result["same_home_new_default"]["model"]
        and default_anchor in result["same_home_new_default"]["model"])
    first_sequence = result["transitions"]
    second_sequence = result["second_model_transitions"]
    proven = (
        not result["errors"]
        and result["after_first_model"]["thinking"] == "xhigh"
        and result["after_second_model"]["thinking"] == "low"
        and len(first_sequence) > 1 and first_sequence[1] == "high"
        and len(second_sequence) > 1 and second_sequence[1] == "high"
        and result["second_instance_unchanged"] is True
        and result["fresh_default_unchanged"] is True
        and result["same_home_new_default_restores_last_variant"] is True
        and result["opencode_json_unchanged"] is True
        and not result["config_allowlist_violations"])
    if proven:
        result["field_effect"] = "proven"
    else:
        result["errors"].append("evidence_incomplete")
    return result


def main(live):
    commands, roots, metadata = installed_commands() if live else ({}, [], {})
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Mock)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        with tempfile.TemporaryDirectory(prefix="kaya-native-isolated-") as root:
            sandbox = Sandbox(root, roots, server.server_port)
            before_probe = manifest(sandbox.home)
            proof = sandbox.prove(server.server_port)
            report = {"isolation": proof, "installation_metadata_only": metadata,
                      "fixture_manifest_before": before_probe, "fixture_manifest_after_probe": manifest(sandbox.home),
                      "agents": {}, "permission_session_only": "not_proven",
                      "field_evidence": [], "field_effect": "not_proven",
                      "note": "本基座只提供隔离交互、样式帧与证据容器；通用启动探测未执行任何字段操作，不构成字段生效或 session-only 证据"}
            if sandbox.proven:
                for name, command in commands.items():
                    before = manifest(sandbox.home)
                    # codex 需要本地别名目录（`/model <别名>` 只认目录里的
                    # 模型）；其余 agent 的 fixture 已在 Sandbox 里就绪。
                    prepare = None
                    if name == "codex":
                        prepare = lambda box: box.prepare_codex(command)
                        prepare(sandbox)
                    version = sandbox.capture([*command, "--version"])
                    # Kimi两个独立真实进程，共享同一临时HOME；记录启动/配置证据，
                    # 没达到可操作TUI不发permission命令、更不伪称session-only。
                    first = sandbox.tui(command)
                    between = manifest(sandbox.home)
                    second = sandbox.tui(command) if name == "kimi" else None
                    # 双实例并发观测 + 全新默认状态实例基线；两者都不改任何配置。
                    dual = sandbox.dual_instance_probe(command)
                    fresh = sandbox.capture_default([*command, "--version"], prepare=prepare)
                    after = manifest(sandbox.home)
                    report["agents"][name] = {"version": version, "first": first, "second": second,
                                              "dual_instance": dual, "fresh_default": fresh,
                                              "fresh_default_unchanged": (version_fingerprint(fresh)
                                                                          == version_fingerprint(version)),
                                              "version_fingerprint": version_fingerprint(version),
                                              "manifest_before": before, "manifest_between": between,
                                              "manifest_after": after,
                                              "config_diff": config_diff(before, after),
                                              "field_evidence": [], "field_effect": "not_proven"}
                # Kimi Permission 的**真实字段**验收：A 改 / B 不变 / C 默认不变 /
                # 配置无未声明写入 —— 四条齐了才声明生效，否则保持 not_proven。
                kimi = commands.get("kimi")
                if kimi:
                    evidence = kimi_permission_evidence(kimi, server.server_port, roots)
                    report["kimi_permission"] = evidence
                    report["permission_session_only"] = evidence["field_effect"]
                    thinking = kimi_thinking_evidence(kimi, server.server_port, roots)
                    report["kimi_thinking"] = thinking
                    report["thinking_session_only"] = thinking["field_effect"]
                # Codex 模型字段的**真实字段**验收（同一套四段判据）。
                codex = commands.get("codex")
                if codex:
                    evidence = codex_model_evidence(codex, server.server_port, roots)
                    report["codex_model"] = evidence
                    report["codex_model_session_only"] = evidence["field_effect"]
                    thinking = codex_thinking_evidence(codex, server.server_port, roots)
                    report["codex_thinking"] = thinking
                    report["codex_thinking_session_only"] = thinking["field_effect"]
                    permission = codex_permission_evidence(codex, server.server_port, roots)
                    report["codex_permission"] = permission
                    report["codex_permission_session_only"] = permission["field_effect"]
                # OpenCode 模型字段（样式焦点证据 + 三实例 session-only）。
                opencode = commands.get("opencode")
                if opencode:
                    evidence = opencode_model_section(opencode, server.server_port, roots)
                    report["opencode_model"] = evidence
                    report["opencode_model_session_only"] = evidence["field_effect"]
                    # 搜索兜底路径的真机证据(目标**不在可见区**时才会走)。
                    search = opencode_model_search_section(opencode, server.server_port, roots)
                    report["opencode_model_search"] = search
                    report["opencode_model_search_session_only"] = search["field_effect"]
                    thinking = opencode_thinking_evidence(opencode, server.server_port, roots)
                    report["opencode_thinking"] = thinking
                    report["opencode_thinking_session_only"] = thinking["field_effect"]
            print(json.dumps(report, ensure_ascii=False, indent=2))
            return 0 if sandbox.proven else 1
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=2)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--live", action="store_true")
    raise SystemExit(main(parser.parse_args().live))
