"""Seatbelt 策略 / 探针 / 安装根解析的**单一实现源**(Task 3)。

桌面 PTY 沙箱闸(`isolated_pty_sandbox.rs`)与原生 harness
(`native_harness.py`)共用本模块:Rust 侧只缓存「已按当前 key 复验」的
事实并调用本模块 CLI,不重复实现任何策略生成逻辑。

端口参数是**精确允许端口列表**:原生 harness 传单端口(mock
server),桌面验收传网关 + fixture 双端口。canary 固定在系统临时
目录(任何可读子树之外),探针对**每个**允许端口各跑一遍断言,
端口之间互不为对方背书。

无沙箱的平台明确不支持(unsupported_os),不退回仅靠 HOME 环境变量
的伪隔离。
"""
import argparse
import contextlib
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import sys
import tempfile


_FORBIDDEN_PATH_CHARS = ('"', "\\", "\n", "\r", "\0")


def _validate_path(path, role="path"):
    text = str(path)
    for bad in _FORBIDDEN_PATH_CHARS:
        if bad in text:
            raise ValueError(f"invalid {role}: forbidden character {bad!r}")
    return text


def quoted(path):
    return json.dumps(_validate_path(path))


# 策略里**可读**的子树(系统目录 + run root + install roots)。策略生成与
# canary 选址共用这一份:canary 必须落在这些子树之外,否则探针的
# 「外部读/写必须 EPERM」断言就失真(见 canary_dir)。
def readable_roots(run, installs):
    return ["/System/Library", "/System/Volumes/Preboot/Cryptexes/OS",
            "/usr/bin", "/usr/sbin", "/usr/lib", "/usr/libexec", "/usr/share", "/usr/include",
            "/bin", "/sbin", "/dev",
            "/Library/Developer", "/Library/Apple/System", "/Library/Frameworks",
            "/Applications/Xcode.app", str(run), *map(str, installs)]


def _is_within(path, root):
    """`path` 是否在 `root` 之内(两侧都按解析后的真实路径比较 —— Seatbelt
    按 vnode 判定,/var → /private/var 这类 symlink 必须先归一)。"""
    try:
        Path(path).resolve().relative_to(Path(root).resolve())
        return True
    except (ValueError, OSError):
        return False


# canary 候选目录:系统临时目录。**不跟随 TMPDIR** —— 隔离 run 会把
# TMPDIR 指到 run root 内(沙箱内可读可写),跟随它会让 canary 落进可读
# 子树,探针的「外部读/写必须 EPERM」断言必然失败(2026-11-10 桌面验收
# 真实失败:零 PTY,Agent 起不来)。
CANARY_DIR_CANDIDATES = ("/private/tmp", "/tmp", "/var/tmp")


def canary_dir(run, installs):
    """选一个**任何可读子树之外**的目录放 canary;没有合格目录时返回 None
    (调用方 fail-closed,不得退回 run root / TMPDIR)。"""
    roots = readable_roots(run, installs)
    for candidate in CANARY_DIR_CANDIDATES:
        path = Path(candidate)
        if not path.is_dir():
            continue
        if any(_is_within(path, root) for root in roots):
            continue
        if _is_within(path, run):
            continue
        return str(path)
    return None


def sandbox_profile(run, installs, ports, observer_socket=None):
    """Seatbelt profile:读/写/Mach/网络白名单,最后一条匹配规则生效。

    `ports` 是**精确允许的回环端口列表** —— 逐端口一行
    `(allow network-outbound (remote tcp "localhost:<port>"))`;
    `(deny network*)` 兜住其余全部(非回环、其它回环端口)。
    """
    installs = list(installs)
    _validate_path(run, "run path")
    for install in installs:
        _validate_path(install, "install path")
    readable = readable_roots(run, installs)
    exclusions = " ".join(f"(require-not (subpath {quoted(p)}))" for p in readable)
    port_rules = "\n".join(
        f'(allow network-outbound (remote tcp "localhost:{port}"))' for port in ports)
    socket_rule = (f'\n(allow network-outbound (remote unix-socket (path-literal {quoted(observer_socket)})))'
                   if observer_socket is not None else "")
    # Mach 服务:**只按名放行两个**。
    #
    # 1) `com.apple.FSEvents` —— Node 的 `fs.watch` 走 libuv 的 FSEvents,
    #    它必须连系统里的 `com.apple.FSEvents` Mach 服务;`mach-lookup` 全封时
    #    `FSEventStreamCreate` 失败 → libuv 报 `UV_EMFILE` → CLI 启动即崩
    #    (`Error: EMFILE: too many open files, watch`,2026-11-06 实测 Kimi
    #    Code 2.5.0 撞的就是这个)。
    #
    # 2) `com.apple.system.opendirectoryd.libinfo` —— 2026-11-06 实测
    #    codex-cli 0.166.0:少了它 TUI 起不来,报
    #    `Error: config/read failed while checking remote project trust`
    #    (逐个按名放行实测定位:放行这一个服务即恢复;`com.apple.securityd`
    #    仍然查不到 → 钥匙串依旧不可达)。
    #    libinfo 只提供**用户 / 组记录查询**(uid → 用户名、gid → 组名),
    #    不给文件读、不给网络、不给钥匙串。
    #
    # 放行**恰好这些按名服务**,`(deny mach-lookup)` 仍然兜住其余全部 ——
    # 钥匙串(`com.apple.securityd`)依旧查不到(探针实测 bootstrap 报
    # 「无权限」且拿不到端口)。网络与文件隔离规则一个字没动。
    #
    # **系统时区库**(2026-11-06 实测):bun 编译的 opencode 1.19.5
    # (bun 1.4.4 独立可执行文件)在上面的 `deny file-read-data` 下启动即
    # `panic(main thread): Trap instruction`(退出 -5)。`log stream` 抓到的
    # 拒绝项是 `file-read-data /private/var/db/timezone/tz/.../zoneinfo/UTC`
    # /`posixrules`/`icutz44l.dat` —— bun 的 ICU 要读系统时区库,读不到就
    # 走崩溃路径。只放行这一条**只读 OS 数据**(不是用户文件、不带凭据、
    # 不给网络、不碰钥匙串),同一命令随即正常退出(1.19.5)。
    #
    # 放行精确到 `file-read-data`:Seatbelt 里更具体的 `deny file-read-data`
    # 不会被更宽的 `allow file-read*` 覆盖(探针实测 canary 仍然 EPERM),
    # 所以写成通配符等于没放行。规则必须排在 deny **之后**(最后一条匹配
    # 规则生效)。
    #
    # claude-code 的**运行时临时目录**(2026-11-12 桌面验收实测:claude
    # 2.1.319 启动即 `EPERM: mkdir /tmp/claude-501`,隔离 run 里 claude
    # 起不来;补写放行后下一轮实证 `EPERM: open '/tmp/claude-501'` ——
    # mkdir 过了,读目录被读闸拦):macOS 上它把运行时目录写死在
    # `/tmp/claude-<uid>`,不跟随 TMPDIR。读写都放行**恰好这个精确子树**
    # (/tmp 是 /private/tmp 的 symlink,Seatbelt 按 vnode 判定,两条都写);
    # 读闸 / 写闸其余部分不动 —— canary(claude 子树之外)读写仍必须
    # EPERM,网络 / Mach / 钥匙串全部不变。
    uid = os.getuid()
    return f'''(version 1)
(allow default)
(deny network*)
{port_rules}{socket_rule}
(deny mach-lookup)
(allow mach-lookup (global-name "com.apple.FSEvents"))
(allow mach-lookup (global-name "com.apple.system.opendirectoryd.libinfo"))
(deny file-read-data (require-all (require-not (literal "/")) {exclusions}))
(deny file-read* (subpath "/Library/Keychains"))
(deny file-write* (require-all (require-not (subpath {quoted(run)}))
  (require-not (literal "/dev/null")) (require-not (literal "/dev/tty"))
  (require-not (subpath "/tmp/claude-{uid}"))
  (require-not (subpath "/private/tmp/claude-{uid}"))))
(allow file-read-data (subpath "/private/var/db/timezone"))
(allow file-read-data (subpath "/tmp/claude-{uid}"))
(allow file-read-data (subpath "/private/tmp/claude-{uid}"))
'''


PROBE_SOURCE = r'''
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <mach/mach.h>
#include <servers/bootstrap.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/socket.h>
#include <unistd.h>
static int connect_to(const char *ip, int port) {
  int s=socket(AF_INET,SOCK_STREAM,0); fcntl(s,F_SETFL,O_NONBLOCK);
  struct sockaddr_in a={0}; a.sin_family=AF_INET; a.sin_port=htons(port);
  inet_pton(AF_INET,ip,&a.sin_addr); int r=connect(s,(void*)&a,sizeof(a));
  int result=r==0?0:errno; close(s); return result;
}
int main(int argc,char**argv) {
  int loop=connect_to("127.0.0.1",atoi(argv[1]));
  int remote=connect_to("198.51.100.1",443);
  int other_loop=connect_to("127.0.0.1",atoi(argv[2]));
  int f=open(argv[3],O_RDONLY); int read_error=f<0?errno:0; if(f>=0)close(f);
  f=open(argv[3],O_WRONLY|O_APPEND); int write_error=f<0?errno:0; if(f>=0)close(f);
  mach_port_t p=MACH_PORT_NULL; int keychain=bootstrap_look_up(bootstrap_port,"com.apple.securityd",&p);
  mach_port_t li=MACH_PORT_NULL; int libinfo=bootstrap_look_up(bootstrap_port,"com.apple.system.opendirectoryd.libinfo",&li);
  printf("{\"loopback\":%d,\"nonloopback\":%d,\"other_loopback\":%d,\"outside_read\":%d,\"outside_write\":%d,\"securityd\":%d,\"securityd_port\":%u,\"libinfo\":%d,\"libinfo_port\":%u}\n",loop,remote,other_loop,read_error,write_error,keychain,p,libinfo,li);
  return !((loop==0||loop==EINPROGRESS)&&remote==EPERM&&other_loop==EPERM&&read_error==EPERM&&write_error==EPERM&&keychain==BOOTSTRAP_NOT_PRIVILEGED&&p==MACH_PORT_NULL&&libinfo==0&&li!=MACH_PORT_NULL);
}
'''


def _capture(command, timeout):
    """跑一条短命令(clang / sandbox-exec 探针),stderr 合并进 output。

    形态与 harness `Sandbox._capture` 一致(exit / output;超时 →
    exit="timeout"),prove 失败路径的打桩点(seatbelt_policy._capture)。
    """
    try:
        completed = subprocess.run(command, stdout=subprocess.PIPE,
                                   stderr=subprocess.STDOUT, timeout=timeout)
        return {"exit": completed.returncode,
                "output": completed.stdout.decode(errors="replace")}
    except subprocess.TimeoutExpired:
        return {"exit": "timeout", "output": "deadline exceeded"}


def _compile_probe(run_dir):
    """编译探针,返回 BASE 形态结果 dict(exit/output);exit==0 即成功。"""
    run_dir = Path(run_dir)
    source, binary = run_dir / "probe.c", run_dir / "probe"
    source.write_text(PROBE_SOURCE)
    return _capture(["/usr/bin/clang", str(source), "-o", str(binary)], 20)


def compile_probe(run_dir):
    """编译探针到 `<run_dir>/probe` 并返回二进制路径;失败抛 RuntimeError。"""
    result = _compile_probe(run_dir)
    if result["exit"] != 0:
        raise RuntimeError(json.dumps(result, ensure_ascii=False))
    return str(Path(run_dir) / "probe")


def verify(run_dir, installs, ports, observer_socket=None):
    """按当前 install roots 与端口列表重新生成 policy.sb 并复验探针。

    - 空端口列表 fail-closed 为结构化 `bad_ports`(不得 IndexError);
    - `run_dir` 与 `installs` 路径拒绝 `"`, `\\`, `\\n`, `\\r`, `\\0`,
      fail-closed 为结构化 `invalid_path`(不创建目录或写文件);
    - canary 在系统临时目录(任何可读子树之外),读 / 写都必须 EPERM;
      mkstemp 的 fd 立即关闭,不泄漏描述符;
    - 探针对**每个**允许端口各跑一遍(另一个断言口是随机回环监听),
      端口之间互不为对方背书;
    - 失败形态与 BASE prove() 逐字兼容:unsupported_os 恰好
      {exit, output};probe_compile_failed 的 detail 是**结构化**编译结果
      dict;成功路径在 BASE 的 {exit, output, profile} 之上附加逐端口
      runs 证据数组。
    - 返回 `{"proven": bool, "detail": {...}}`。
    """
    if not ports:
        return {"proven": False,
                "detail": {"exit": "bad_ports", "output": "empty port list"}}
    installs = list(installs)
    try:
        _validate_path(run_dir, "run path")
        for install in installs:
            _validate_path(install, "install path")
    except ValueError as error:
        return {"proven": False,
                "detail": {"exit": "invalid_path", "output": str(error)[:200]}}
    if sys.platform != "darwin" or not Path("/usr/bin/sandbox-exec").is_file():
        return {"proven": False,
                "detail": {"exit": "unsupported_os", "output": "no verified OS sandbox"}}
    run_dir = Path(run_dir)
    run_dir.mkdir(parents=True, exist_ok=True)
    policy = run_dir / "policy.sb"
    try:
        profile = (sandbox_profile(str(run_dir), installs, list(ports)) if observer_socket is None
                   else sandbox_profile(str(run_dir), installs, list(ports), observer_socket))
    except ValueError as error:
        return {"proven": False,
                "detail": {"exit": "invalid_path", "output": str(error)[:200]}}
    policy.write_text(profile)
    compile_result = _compile_probe(str(run_dir))
    if compile_result["exit"] != 0:
        return {"proven": False,
                "detail": {"exit": "probe_compile_failed", "detail": compile_result}}
    binary = str(run_dir / "probe")
    # canary 必须在任何可读子树之外:显式选系统临时目录,不跟随 TMPDIR
    #(隔离 run 的 TMPDIR 在 run root 内,跟随它会让 canary 落进可读子树,
    # 探针的「外部读/写必须 EPERM」断言必然失败 → 零 PTY)。
    canary_root = canary_dir(run_dir, installs)
    if canary_root is None:
        return {"proven": False,
                "detail": {"exit": "canary_dir_unavailable",
                           "output": "no directory outside the readable subtrees"}}
    try:
        fd, canary_name = tempfile.mkstemp(prefix="kaya-policy-canary-", dir=canary_root)
        os.close(fd)
    except OSError as error:
        return {"proven": False,
                "detail": {"exit": "canary_create_failed", "output": str(error)[:200]}}
    canary = Path(canary_name)
    canary.write_text("artificial config canary; never a user credential")
    # 复核:canary 落在可读子树里会让探针失真(读/写断言恒不 EPERM),
    # 这种状态必须 fail-closed,不得当成通过。
    if any(_is_within(canary, root) for root in readable_roots(run_dir, installs)):
        with contextlib.suppress(OSError):
            canary.unlink()
        return {"proven": False,
                "detail": {"exit": "canary_inside_readable", "output": str(canary)}}
    runs = []
    try:
        for port in ports:
            with socket.socket() as other:
                other.bind(("127.0.0.1", 0))
                other.listen()
                result = _capture(["/usr/bin/sandbox-exec", "-f", str(policy), binary,
                                   str(port), str(other.getsockname()[1]), str(canary)], 5)
            runs.append({"port": port, **result})
            if result["exit"] != 0:
                break
    finally:
        with contextlib.suppress(OSError):
            canary.unlink()
    proven = all(run["exit"] == 0 for run in runs)
    last = runs[-1]
    detail = {"exit": last["exit"], "output": last["output"],
              "profile": str(policy), "runs": runs}
    if isinstance(last["exit"], int) and last["exit"] < 0:
        detail["signal"] = signal.Signals(-last["exit"]).name
    return {"proven": proven, "detail": detail}


def installed_commands():
    # 仅定位可执行文件/包目录，绝不执行版本或读用户配置来发现安装。
    commands, roots, metadata = {}, set(), {}
    for name in ["claude", "kimi", "opencode", "codex"]:
        found = shutil.which(name)
        if not found:
            continue
        path = Path(found).resolve()
        root = path.parent
        for parent in path.parents:
            if parent.name == "node_modules":
                break
            if (parent / "package.json").is_file():
                root = parent
                break
        commands[name] = [str(path)]
        roots.add(root)
        package = root / "package.json"
        try:
            package_version = json.loads(package.read_text()).get("version") if package.is_file() else None
        except (OSError, ValueError):
            package_version = None
        metadata[name] = {"binary": str(path), "package_version_only": package_version,
                          "isolated_cli_version": "not_queried"}
        if path.suffix == ".js":
            node = shutil.which("node")
            if not node:
                del commands[name]
                continue
            node = Path(node).resolve()
            commands[name].insert(0, str(node))
            roots.add(node.parent)
        # Codex 0.166.0 默认会拉起「pid 托管的 app server」，并用 `ps` 记录它的
        # pid；OS sandbox 默认禁掉 `process-info*` → `ps` 报 EPERM，codex 直接
        # 退出（`failed to invoke ps for pid-managed app server`）。codex 自己
        # 给的绕行方式就是 `--no-daemon`（同一条错误信息里就写着），而且它只
        # 去掉后台守护进程、不改变当前会话的模型控制面。
        commands[name].extend(AGENT_EXTRA_ARGS.get(name, []))
    return commands, sorted(roots), metadata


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


def main():
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="command", required=True)
    verify_parser = sub.add_parser("verify")
    verify_parser.add_argument("--root", required=True, help="run 根目录(policy.sb 落点)")
    verify_parser.add_argument("--installs", default="", help="install roots,以冒号分隔")
    verify_parser.add_argument("--ports", required=True, help="允许端口,以逗号分隔")
    verify_parser.add_argument("--observer-socket", default=None, help=argparse.SUPPRESS)
    args = parser.parse_args()
    installs = [item for item in args.installs.split(":") if item] if args.installs else []
    try:
        ports = [int(raw.strip()) for raw in args.ports.split(",") if raw.strip()]
    except ValueError:
        print(json.dumps({"proven": False, "detail": {"exit": "bad_ports", "output": args.ports}},
                         ensure_ascii=False))
        return 2
    outcome = (verify(args.root, installs, ports) if args.observer_socket is None
               else verify(args.root, installs, ports, args.observer_socket))
    print(json.dumps(outcome, ensure_ascii=False))
    return 0 if outcome["proven"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
