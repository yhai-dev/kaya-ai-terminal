import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import unittest
import sys
from unittest.mock import patch

sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("native_harness", Path(__file__).with_name("native_harness.py"))
h = importlib.util.module_from_spec(spec)
spec.loader.exec_module(h)

# 策略单一实现源(Task 3):seatbelt_policy 与 native_harness 同目录。
# live.rs 的 python_script 用 `-I` 隔离模式运行(脚本目录**不在** sys.path),
# 与上方加载 native_harness 同法按文件位置加载;普通 unittest 直跑走直接 import。
try:
    from seatbelt_policy import (
        PROBE_SOURCE,
        compile_probe,
        installed_commands,
        quoted,
        sandbox_profile,
        verify,
    )
    import seatbelt_policy
except ImportError:
    _policy_spec = importlib.util.spec_from_file_location(
        "seatbelt_policy", Path(__file__).with_name("seatbelt_policy.py"))
    seatbelt_policy = importlib.util.module_from_spec(_policy_spec)
    _policy_spec.loader.exec_module(seatbelt_policy)
    PROBE_SOURCE = seatbelt_policy.PROBE_SOURCE
    compile_probe = seatbelt_policy.compile_probe
    installed_commands = seatbelt_policy.installed_commands
    quoted = seatbelt_policy.quoted
    sandbox_profile = seatbelt_policy.sandbox_profile
    verify = seatbelt_policy.verify


def renderer_ready():
    # 渲染器需要 node 与仓库已声明的 @xterm/headless；无 node_modules 的
    # CI Rust 腿会跳过这些用例，本地 npm ci 后完整执行。
    try:
        return h.renderer_available()
    except Exception:
        return False


def write_tui_fixture(root):
    """合成 TUI fixture：吐一帧带背景色的 ANSI 画面后保持存活，不启动真实 Agent。"""
    fixture = Path(root) / "fixture-tui.sh"
    fixture.write_text(
        "#!/bin/sh\n"
        "printf '\\033[41mfocused\\033[0m\\r\\nplain\\r\\n'\n"
        "while :; do sleep 0.05; done\n")
    fixture.chmod(0o755)
    return fixture


def write_changing_fixture(root):
    """合成 fixture：先输出一行，稍后再改写画面 —— 可见状态会随时间变化。"""
    fixture = Path(root) / "fixture-changing.sh"
    fixture.write_text(
        "#!/bin/sh\n"
        "printf 'STATE-ONE\\r\\n'\n"
        "sleep 0.4\n"
        "printf 'STATE-TWO\\r\\n'\n"
        "while :; do sleep 0.05; done\n")
    fixture.chmod(0o755)
    return fixture


def write_noisy_fixture(root):
    """合成 fixture：吐出远超 64KiB 的噪声，末尾留一个可读标记。"""
    fixture = Path(root) / "fixture-noisy.sh"
    fixture.write_text(
        "#!/bin/sh\n"
        "dd if=/dev/zero bs=1024 count=200 2>/dev/null | tr '\\0' 'A'\n"
        "printf '\\nTAIL-MARKER\\n'\n"
        "while :; do sleep 0.05; done\n")
    fixture.chmod(0o755)
    return fixture


class Isolation(unittest.TestCase):
    def test_environment_never_inherits_real_home_credentials_or_proxy(self):
        with tempfile.TemporaryDirectory() as root, patch.dict(os.environ, {
            "HOME": "/fixture-real-home", "OPENAI_API_KEY": "fixture-private-key",
            "HTTPS_PROXY": "http://fixture-proxy", "NODE_OPTIONS": "--require fixture-hook",
        }):
            home, temp = Path(root) / "home", Path(root) / "tmp"
            env = h.isolated_env(home, temp, 54321)
            self.assertEqual(env["HOME"], str(home))
            self.assertNotIn("fixture-private-key", env.values())
            self.assertNotIn("HTTPS_PROXY", env)
            self.assertNotIn("NODE_OPTIONS", env)
            for key in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME", "CLAUDE_CONFIG_DIR", "KIMI_HOME", "KIMI_CODE_HOME", "CODEX_HOME"]:
                self.assertTrue(Path(env[key]).is_relative_to(home), key)

    def test_unproven_sandbox_blocks_even_version_or_tui_launch(self):
        with tempfile.TemporaryDirectory() as root:
            sandbox = h.Sandbox(root, [], 54321)
            with patch.object(h.subprocess, "Popen") as spawn:
                with self.assertRaisesRegex(RuntimeError, "zero CLI launches"):
                    sandbox.capture(["fake-agent", "--version"])
                with self.assertRaisesRegex(RuntimeError, "zero CLI launches"):
                    sandbox.tui(["fake-agent"])
                spawn.assert_not_called()

    def test_config_manifest_contains_only_our_fixtures_and_never_follows_symlinks(self):
        with tempfile.TemporaryDirectory() as root:
            sandbox = h.Sandbox(root, [], 54321)
            outside = Path(root) / "outside"
            outside.write_text("artificial-private-fixture")
            (sandbox.home / "link").symlink_to(outside)
            before = h.manifest(sandbox.home)
            self.assertEqual(before["link"], "symlink-not-followed")
            self.assertEqual(set(before), {".claude.json", ".claude/settings.json", ".kimi-code/config.toml",
                                           ".codex/config.toml", ".config/opencode/opencode.json", "link"})
            outside.write_text("changed-outside")
            self.assertEqual(before, h.manifest(sandbox.home))
            (sandbox.home / ".kimi-code/config.toml").write_text("changed-fixture-config")
            self.assertNotEqual(before, h.manifest(sandbox.home))

    def test_manifest_tolerates_entries_vanishing_during_the_walk(self):
        # 活的 CLI 会在扫描期间建 / 删自己的锁文件(实测 Kimi Code 的
        # `.kimi-code/.projects-write-lock.lock`)—— 目录项在 scandir 与 stat
        # 之间消失会让 `rglob` 抛 FileNotFoundError,整轮真机验收崩掉。
        # 清单必须能跳过它,而不是让整轮失败。
        with tempfile.TemporaryDirectory() as root:
            sandbox = h.Sandbox(root, [], 54321)
            (sandbox.home / "gone").mkdir()
            (sandbox.home / "gone" / "lock").write_text("x")
            real_scandir = os.scandir

            def flaky_scandir(path, *args, **kwargs):
                if str(path).endswith("gone"):
                    raise FileNotFoundError(2, "No such file or directory", str(path))
                return real_scandir(path, *args, **kwargs)

            with patch.object(h.os, "scandir", flaky_scandir):
                before = h.manifest(sandbox.home)
            # 消失的目录被跳过,其余条目照常采集(不抛异常)。
            self.assertIn(".claude.json", before)
            self.assertNotIn("gone/lock", before)

    def test_child_cleanup_reaps_on_exception_and_normal_exit(self):
        for fail in [False, True]:
            try:
                with h.child_process(["/bin/sleep", "5"], env={}, stdin=h.subprocess.DEVNULL,
                                     stdout=h.subprocess.DEVNULL, stderr=h.subprocess.DEVNULL) as proc:
                    if fail:
                        raise ValueError("fixture failure")
            except ValueError:
                pass
            self.assertIsNotNone(proc.poll())
            with self.assertRaises(ChildProcessError):
                os.waitpid(proc.pid, os.WNOHANG)

    @unittest.skipUnless(sys.platform == "darwin", "macOS killpg semantics")
    def test_child_cleanup_survives_exited_group_leader(self):
        # 组长先退出且未回收时 macOS 对只剩僵尸的进程组报 EPERM，
        # 回收不得因此中断证据收集。
        with h.child_process(["/bin/sh", "-c", "exit 0"], env={}, stdin=subprocess.DEVNULL,
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as proc:
            state, deadline = "", time.monotonic() + 5
            while time.monotonic() < deadline:
                state = subprocess.run(["/bin/ps", "-o", "stat=", "-p", str(proc.pid)],
                                       capture_output=True, text=True).stdout.strip()
                if state.startswith("Z"):
                    break
                time.sleep(0.05)
            self.assertTrue(state.startswith("Z"), state)
        self.assertIsNotNone(proc.poll())

    def test_profile_allows_only_literal_root_for_dyld(self):
        with tempfile.TemporaryDirectory() as root:
            profile = sandbox_profile(Path(root), [], [54321])
            self.assertIn('(require-not (literal "/"))', profile)
            self.assertNotIn('(require-not (subpath "/"))', profile)

    def test_profile_allows_only_the_fsevents_mach_service(self):
        """Mach 服务只按名放行 —— Keychain 路径必须仍然全封。

        Node 的 `fs.watch` 走 libuv 的 FSEvents,它要连系统里的
        `com.apple.FSEvents` Mach 服务;沙箱把 `mach-lookup` 全封时,
        `FSEventStreamCreate` 失败 → libuv 报 `UV_EMFILE` → Kimi 启动
        即崩(`EMFILE: too many open files, watch`)。

        2026-11-06 实测 codex-cli 0.166.0 还多要一个
        `com.apple.system.opendirectoryd.libinfo`(少它 TUI 起不来,报
        `config/read failed while checking remote project trust`):它只提供
        用户 / 组记录查询,不给文件读、不给网络、不给钥匙串。

        因此放行**恰好这两个**按名服务:`(deny mach-lookup)` 仍在 ——
        `com.apple.securityd`(钥匙串)仍然查不到。
        """
        with tempfile.TemporaryDirectory() as root:
            profile = sandbox_profile(Path(root), [], [54321])
            self.assertIn("(deny mach-lookup)", profile)
            self.assertIn('(allow mach-lookup (global-name "com.apple.FSEvents"))', profile)
            self.assertIn(
                '(allow mach-lookup (global-name "com.apple.system.opendirectoryd.libinfo"))',
                profile)
            # 不允许「整体放行 mach-lookup」(那会让钥匙串路径重新打开)。
            self.assertNotIn("(allow mach-lookup)\n", profile)
            self.assertNotIn("(allow mach-lookup)\r\n", profile)
            # 钥匙串服务永远不在放行名单里。
            self.assertNotIn("com.apple.securityd", profile)
            # 放行规则必须出现在 deny 之后(sandbox 取最后一条匹配规则)。
            self.assertGreater(profile.index("(allow mach-lookup (global-name"),
                            profile.index("(deny mach-lookup)"))

    def test_profile_allows_claude_runtime_tmp_dir_reads_and_writes(self):
        """claude-code 在 macOS 上把运行时目录写死在 `/tmp/claude-<uid>`
        (不跟随 TMPDIR;2026-11-12 桌面验收实测:claude 2.1.319 启动即
        `EPERM: mkdir /tmp/claude-501`;补写放行后下一轮实证
        `EPERM: open '/tmp/claude-501'` —— mkdir 过了,读目录被读闸拦)。

        读写都放行**恰好这个精确子树**(外加 /private/tmp 真实路径 ——
        /tmp 是它的 symlink,Seatbelt 按 vnode 判定):读闸 / 写闸的其余
        部分一个字不动 —— canary(系统临时目录下、claude 子树之外)读写
        仍必须 EPERM,网络 / Mach / 钥匙串全部不变。
        """
        with tempfile.TemporaryDirectory() as root:
            profile = sandbox_profile(Path(root), [], [54321])
            uid = os.getuid()
            self.assertIn(f'(require-not (subpath "/tmp/claude-{uid}"))', profile)
            self.assertIn(f'(require-not (subpath "/private/tmp/claude-{uid}"))', profile)
            # 读也要放行(run 2 实证:mkdir 过了,open 目录被读闸拦)。
            self.assertIn(f'(allow file-read-data (subpath "/tmp/claude-{uid}"))', profile)
            self.assertIn(f'(allow file-read-data (subpath "/private/tmp/claude-{uid}"))', profile)
            # 只放行 claude 自己的运行时子树 —— /tmp 整体的写拒绝仍在
            # (canary 探针的 outside_write 断言不受影响)。
            self.assertNotIn('(require-not (subpath "/tmp"))', profile)
            self.assertNotIn('(require-not (subpath "/private/tmp"))', profile)
            self.assertNotIn('(allow file-write', profile)

    def test_profile_allows_the_os_timezone_database_read_only(self):
        """bun 编译的 opencode 在沙箱里读不到**系统时区库**会 SIGTRAP 崩溃。

        2026-11-06 实测(opencode 1.19.5 = bun 1.4.4 独立可执行文件):
        在本隔离 profile 下 `opencode --version` 直接
        `panic(main thread): Trap instruction` 退出(-5)。`log stream`
        抓到的拒绝项里有

        ```text
        deny(1) file-read-data /private/var/db/timezone/tz/2026c.1.0/zoneinfo/UTC
        deny(1) file-read-data /private/var/db/timezone/tz/2026c.1.0/zoneinfo/posixrules
        deny(1) file-read-data /private/var/db/timezone/tz/2026c.1.0/icutz/icutz44l.dat
        ```

        放行**系统时区库**(只读 OS 数据 —— 不是用户文件、不带凭据)后
        同一命令正常退出(1.19.5)。

        两条纪律:
        1. 放行的是 **`file-read-data`** 而不是 `file-read*` 通配 —— 实测
           Seatbelt 里更具体的 `deny file-read-data` 不会被更宽的
           `allow file-read*` 覆盖(探针实测:canary 仍然 EPERM),所以
           必须精确到 `file-read-data`;
        2. 放行规则必须排在 `deny file-read-data` **之后**(sandbox 取最后
           一条匹配规则)。
        """
        with tempfile.TemporaryDirectory() as root:
            profile = sandbox_profile(Path(root), [], [54321])
            allow = '(allow file-read-data (subpath "/private/var/db/timezone"))'
            self.assertIn(allow, profile)
            # 必须排在 deny 之后(最后一条匹配规则生效)。
            self.assertGreater(profile.index(allow), profile.index("(deny file-read-data"))
            # 精确到 file-read-data:`file-read*` 通配压不过更具体的 deny。
            self.assertNotIn("(allow file-read* (subpath \"/private/var/db/timezone\"))", profile)
            # 只放行系统时区库 —— 钥匙串仍然全封。
            self.assertIn('(deny file-read* (subpath "/Library/Keychains"))', profile)
            # 整条 profile 里**只有三条** file-read-data 放行(系统时区库 +
            # claude 运行时临时目录的 /tmp 与 /private/tmp 两条精确子树,
            # Task 6J);别的读面(用户目录、钥匙串、其它系统路径)一条都没多。
            self.assertEqual(profile.count("(allow file-read-data"), 3)
            self.assertEqual(profile.count("(allow file-read*"), 0)

    @unittest.skipUnless(sys.platform == "darwin" and Path("/usr/bin/sandbox-exec").is_file(), "macOS sandbox only")
    def test_real_probe_still_denies_outside_reads_with_the_timezone_allowance(self):
        """加了时区库放行之后,隔离契约**仍然**成立(探针实测)。

        放行系统时区库不能顺带放开任何别的读面:探针的 canary 在沙箱根
        目录(不在时区库路径下),必须仍然 EPERM;钥匙串仍然查不到。
        """
        server = h.http.server.ThreadingHTTPServer(("127.0.0.1", 0), h.Mock)
        thread = h.threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory() as root:
                sandbox = h.Sandbox(root, [], server.server_port)
                result = sandbox.prove(server.server_port)
                self.assertEqual(result["exit"], 0, result)
                evidence = json.loads(result["output"])
                self.assertNotEqual(evidence["outside_read"], 0)
                self.assertNotEqual(evidence["outside_write"], 0)
                self.assertEqual(evidence["securityd_port"], 0)
                self.assertEqual(evidence["nonloopback"], 1)
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=2)

    def test_failed_probe_reports_signal_and_profile(self):
        with tempfile.TemporaryDirectory() as root:
            sandbox = h.Sandbox(root, [], 54321)
            real_is_file = Path.is_file

            def fake_is_file(self):
                if str(self) == "/usr/bin/sandbox-exec":
                    return True
                return real_is_file(self)

            def fake_capture(command, timeout):
                if command[0].endswith("clang"):
                    return {"exit": 0, "output": ""}
                return {"exit": -6, "output": "probe aborted before main"}

            # Task 3:prove 的策略/探针单一实现源迁到 seatbelt_policy ——
            # 打桩点移到 verify 实际执行所用的模块命名空间(h.verify 的
            # __globals__;-I 模式下测试与 harness 各持一份模块对象,
            # patch 测试侧模块不会影响 harness 那份)。
            with patch.object(h.sys, "platform", "darwin"), \
                    patch.object(Path, "is_file", fake_is_file), \
                    patch.dict(h.verify.__globals__, {"_capture": fake_capture}):
                result = sandbox.prove(54321)
            self.assertEqual(result["exit"], -6)
            self.assertEqual(result["signal"], "SIGABRT")
            self.assertEqual(result["profile"], str(sandbox.profile))
            self.assertFalse(sandbox.proven)

    @unittest.skipUnless(sys.platform == "darwin" and Path("/usr/bin/sandbox-exec").is_file(), "macOS sandbox only")
    def test_real_probe_passes_without_opening_root_subtree(self):
        server = h.http.server.ThreadingHTTPServer(("127.0.0.1", 0), h.Mock)
        thread = h.threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory() as root:
                sandbox = h.Sandbox(root, [], server.server_port)
                result = sandbox.prove(server.server_port)
                self.assertEqual(result["exit"], 0, result)
                self.assertTrue(sandbox.proven)
                evidence = json.loads(result["output"])
                self.assertEqual(evidence["nonloopback"], 1)
                self.assertEqual(evidence["other_loopback"], 1)
                self.assertNotEqual(evidence["outside_read"], 0)
                self.assertNotEqual(evidence["outside_write"], 0)
                # 钥匙串路径仍然全封:`com.apple.securityd` 查不到
                # (bootstrap 报「无权限」),拿不到任何 Mach 端口。
                self.assertEqual(evidence["securityd_port"], 0)
                self.assertNotEqual(evidence["securityd"], 0)
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=2)


class StyledFrames(unittest.TestCase):
    @unittest.skipUnless(renderer_ready(), "node 与 @xterm/headless 不可用")
    def test_headless_frame_preserves_text_and_background_style(self):
        frame = h.render_frame(b"\x1b[41mfocused\x1b[0m\r\nplain", 4, 40)
        self.assertEqual(frame.text.splitlines()[0], "focused")
        focused = [s for s in frame.styles if s["text"] == "focused"]
        self.assertEqual(focused[0]["bg"], 1)

    @unittest.skipUnless(renderer_ready(), "node 与 @xterm/headless 不可用")
    def test_render_frame_coalesces_adjacent_background_runs(self):
        frame = h.render_frame(b"\x1b[41mabcdef\x1b[0mplain", 4, 40)
        self.assertEqual(len(frame.styles), 1)
        run = frame.styles[0]
        self.assertEqual((run["row"], run["start"], run["end"], run["bg"]), (0, 0, 6, 1))
        self.assertEqual(run["text"], "abcdef")

    @unittest.skipUnless(renderer_ready(), "node 与 @xterm/headless 不可用")
    def test_frame_evidence_view_drops_cell_text_and_raw_bytes(self):
        frame = h.render_frame(b"\x1b[41mfocused\x1b[0m", 4, 40)
        evidence = frame.evidence_styles()
        self.assertTrue(evidence)
        for entry in evidence:
            self.assertEqual(set(entry), {"row", "start", "end", "bg"})
        self.assertNotIn("raw", frame.evidence_styles())
        self.assertIsInstance(frame.raw, bytes)

    def test_renderer_missing_dependencies_fail_loudly(self):
        with patch.object(h.shutil, "which", return_value=None):
            with self.assertRaisesRegex(RuntimeError, "node"):
                h.render_frame(b"x", 4, 40)


class InteractiveSessions(unittest.TestCase):
    def test_unproven_sandbox_blocks_interactive_session(self):
        with tempfile.TemporaryDirectory() as root:
            sandbox = h.Sandbox(root, [], 54321)
            with patch.object(h.subprocess, "Popen") as spawn:
                with self.assertRaisesRegex(RuntimeError, "zero CLI launches"):
                    sandbox.open_tui(["fake-agent"])
                spawn.assert_not_called()

    @unittest.skipUnless(renderer_ready(), "node 与 @xterm/headless 不可用")
    def test_interactive_session_reads_synthetic_frame_and_reaps_on_close(self):
        with tempfile.TemporaryDirectory() as root:
            fixture = write_tui_fixture(root)
            session = h.TuiSession(["/bin/sh", str(fixture)], cwd=root)
            try:
                frame = session.read_frame(timeout=5)
                self.assertIn("focused", frame.text)
                self.assertEqual(frame.styles[0]["bg"], 1)
                self.assertIsNone(session.proc.poll())
            finally:
                session.close()
            self.assertIsNotNone(session.proc.poll())
            with self.assertRaises(ChildProcessError):
                os.waitpid(session.proc.pid, os.WNOHANG)

    @unittest.skipUnless(renderer_ready(), "node 与 @xterm/headless 不可用")
    def test_close_reaps_process_group_after_an_exception(self):
        with tempfile.TemporaryDirectory() as root:
            fixture = write_tui_fixture(root)
            with self.assertRaisesRegex(ValueError, "fixture failure"):
                with h.TuiSession(["/bin/sh", str(fixture)], cwd=root) as session:
                    raise ValueError("fixture failure")
            self.assertIsNotNone(session.proc.poll())
            with self.assertRaises(ChildProcessError):
                os.waitpid(session.proc.pid, os.WNOHANG)

    @unittest.skipUnless(renderer_ready(), "node 与 @xterm/headless 不可用")
    def test_close_is_idempotent_and_refuses_further_input(self):
        with tempfile.TemporaryDirectory() as root:
            fixture = write_tui_fixture(root)
            session = h.TuiSession(["/bin/sh", str(fixture)], cwd=root)
            session.close()
            session.close()
            with self.assertRaisesRegex(RuntimeError, "closed"):
                session.send_key("enter")
            with self.assertRaisesRegex(RuntimeError, "closed"):
                session.read_frame(timeout=1)

    @unittest.skipUnless(renderer_ready(), "node 与 @xterm/headless 不可用")
    def test_send_key_accepts_only_the_closed_key_set(self):
        with tempfile.TemporaryDirectory() as root:
            fixture = write_tui_fixture(root)
            session = h.TuiSession(["/bin/sh", str(fixture)], cwd=root)
            try:
                for key in ["enter", "escape", "up", "down", "left", "right", "tab", "backtab"]:
                    session.send_key(key)
                for rejected in ["f1", "space", "ctrl-c", "", "ENTER"]:
                    with self.assertRaisesRegex(ValueError, "unsupported key"):
                        session.send_key(rejected)
            finally:
                session.close()

    @unittest.skipUnless(renderer_ready(), "node 与 @xterm/headless 不可用")
    def test_send_text_rejects_non_ascii_and_control_characters(self):
        with tempfile.TemporaryDirectory() as root:
            fixture = write_tui_fixture(root)
            session = h.TuiSession(["/bin/sh", str(fixture)], cwd=root)
            try:
                with self.assertRaisesRegex(ValueError, "ASCII"):
                    session.send_text("/model 中文")
                with self.assertRaisesRegex(ValueError, "control"):
                    session.send_text("/model\nescape")
                with self.assertRaisesRegex(ValueError, "control"):
                    session.send_text("/model\x07")
            finally:
                session.close()

    @unittest.skipUnless(renderer_ready(), "node 与 @xterm/headless 不可用")
    def test_send_text_is_bounded_and_never_inherits_the_real_environment(self):
        with tempfile.TemporaryDirectory() as root:
            fixture = write_tui_fixture(root)
            session = h.TuiSession(["/bin/sh", str(fixture)], cwd=root)
            try:
                with self.assertRaisesRegex(ValueError, "bounded"):
                    session.send_text("a" * (h.TEXT_LIMIT + 1))
                for leaked in ["HOME", "OPENAI_API_KEY", "ANTHROPIC_API_KEY", "HTTPS_PROXY", "NODE_OPTIONS"]:
                    self.assertNotIn(leaked, session.env)
            finally:
                session.close()


class DualInstanceObservations(unittest.TestCase):
    def _probe(self, root, fixtures, timeout=6):
        sandbox = h.Sandbox(root, [], 54321)
        sessions = []

        def factory(_command):
            fixture = fixtures[len(sessions)]
            session = h.TuiSession(["/bin/sh", str(fixture)], cwd=root)
            sessions.append(session)
            return session

        try:
            return sandbox.dual_instance_probe(["/bin/sh", str(fixtures[0])], timeout=timeout,
                                               session_factory=factory)
        finally:
            for session in sessions:
                session.close()

    @unittest.skipUnless(renderer_ready(), "node 与 @xterm/headless 不可用")
    def test_dual_instance_probe_detects_a_changing_second_instance(self):
        # 旧实现两次快照之间没有重读第二实例，buffer 不变 → 恒为 True（假阳性）。
        with tempfile.TemporaryDirectory() as root:
            fixture = write_changing_fixture(root)
            result = self._probe(root, [fixture, fixture])
            # 旧实现两次快照之间没有重读第二实例 → 恒为 True（假阳性）。
            self.assertIs(result["second_instance_unchanged"], False)
            self.assertTrue(result["second_instance_observable"])

    @unittest.skipUnless(renderer_ready(), "node 与 @xterm/headless 不可用")
    def test_dual_instance_probe_reports_unknown_when_second_instance_is_not_observable(self):
        with tempfile.TemporaryDirectory() as root:
            changing = write_changing_fixture(root)
            exiting = Path(root) / "fixture-exiting.sh"
            exiting.write_text("#!/bin/sh\nexit 0\n")
            exiting.chmod(0o755)
            result = self._probe(root, [changing, exiting])
            self.assertFalse(result["second_instance_observable"])
            self.assertIsNone(result["second_instance_unchanged"])

    @unittest.skipUnless(renderer_ready(), "node 与 @xterm/headless 不可用")
    def test_dual_instance_probe_reports_unknown_for_a_truncated_second_instance(self):
        # 第二实例输出超过 64KiB：屏幕由不完整 tail 重建，不能支持肯定结论。
        with tempfile.TemporaryDirectory() as root:
            noisy = write_noisy_fixture(root)
            result = self._probe(root, [noisy, noisy], timeout=12)
            self.assertTrue(result["second_instance_truncated"])
            self.assertGreater(result["second_instance_dropped_bytes"], 0)
            self.assertFalse(result["second_instance_observable"])
            self.assertIsNone(result["second_instance_unchanged"])

    @unittest.skipUnless(renderer_ready(), "node 与 @xterm/headless 不可用")
    def test_instance_signal_carries_truncation_facts(self):
        with tempfile.TemporaryDirectory() as root:
            noisy = write_noisy_fixture(root)
            sandbox = h.Sandbox(root, [], 54321)
            session = h.TuiSession(["/bin/sh", str(noisy)], cwd=root)
            try:
                deadline = time.monotonic() + 30
                while time.monotonic() < deadline and not session.truncated:
                    session.pump(0.5)
                signal = sandbox._instance_signal(session)
                self.assertIsNotNone(signal)
                self.assertTrue(signal["truncated"])
                self.assertGreater(signal["dropped_bytes"], 0)
            finally:
                session.close()

    def test_truncated_observation_cannot_produce_a_positive_claim(self):
        truncated = {"text": "same", "styles": [], "truncated": True, "dropped_bytes": 4096}
        intact = {"text": "same", "styles": [], "truncated": False, "dropped_bytes": 0}
        # 旧形态（信号里丢掉 truncated）会把两次观察判成相等的肯定结论。
        old_shape = [{"text": truncated["text"], "styles": truncated["styles"]},
                     {"text": truncated["text"], "styles": truncated["styles"]}]
        self.assertEqual(old_shape[0], old_shape[1])
        # 新形态：任一帧被截断 → 未知，不给肯定布尔。
        self.assertIsNone(h.compare_observation_signals(truncated, truncated))
        self.assertIsNone(h.compare_observation_signals(truncated, intact))
        self.assertIsNone(h.compare_observation_signals(intact, truncated))
        self.assertIsNone(h.compare_observation_signals(None, intact))
        # 未截断时照常给布尔结论。
        self.assertIs(h.compare_observation_signals(intact, intact), True)
        changed = {"text": "other", "styles": [], "truncated": False, "dropped_bytes": 0}
        self.assertIs(h.compare_observation_signals(intact, changed), False)


class BoundedOutput(unittest.TestCase):
    def test_pty_output_is_bounded_and_keeps_a_readable_tail(self):
        with tempfile.TemporaryDirectory() as root:
            fixture = write_noisy_fixture(root)
            session = h.TuiSession(["/bin/sh", str(fixture)], cwd=root)
            try:
                deadline = time.monotonic() + 30
                while time.monotonic() < deadline:
                    session.pump(0.5)
                    if b"TAIL-MARKER" in bytes(session.buffer):
                        break
                self.assertTrue(session.truncated)
                self.assertGreater(session.dropped_bytes, 0)
                self.assertLessEqual(len(session.buffer), h.MAX_PTY_BYTES)
                # pty 行规程会把 LF 翻成 CRLF，尾部标记按去行尾后比较。
                self.assertTrue(bytes(session.buffer).rstrip(b"\r\n").endswith(b"TAIL-MARKER"))
            finally:
                session.close()

    @unittest.skipUnless(renderer_ready(), "node 与 @xterm/headless 不可用")
    def test_truncated_session_still_renders_a_current_frame(self):
        with tempfile.TemporaryDirectory() as root:
            fixture = write_noisy_fixture(root)
            session = h.TuiSession(["/bin/sh", str(fixture)], cwd=root)
            try:
                deadline = time.monotonic() + 30
                while time.monotonic() < deadline:
                    session.pump(0.5)
                    if session.truncated and b"TAIL-MARKER" in bytes(session.buffer):
                        break
                frame = session.current_frame()
                self.assertTrue(frame.truncated)
                self.assertIsInstance(frame.text, str)
                self.assertTrue(frame.text)
                self.assertLessEqual(len(session.buffer), h.MAX_PTY_BYTES)
            finally:
                session.close()

    def test_tui_report_output_stays_bounded_on_a_noisy_session(self):
        with tempfile.TemporaryDirectory() as root:
            fixture = write_noisy_fixture(root)
            sandbox = h.Sandbox(root, [], 54321)
            sandbox.proven = True

            def fake_open_tui(self, command, rows=50, cols=160):
                return h.TuiSession(["/bin/sh", str(fixture)], cwd=self.work, env=self.env)

            with patch.object(h.Sandbox, "open_tui", fake_open_tui):
                result = sandbox.tui(["/bin/sh", str(fixture)], timeout=15)
            self.assertTrue(result["output_truncated"])
            self.assertLessEqual(len(result["output"]), h.MAX_PTY_BYTES)


class EvidenceBase(unittest.TestCase):
    def test_capture_default_requires_proven_isolation(self):
        with tempfile.TemporaryDirectory() as root:
            sandbox = h.Sandbox(root, [], 54321)
            with patch.object(h.subprocess, "Popen") as spawn:
                with self.assertRaisesRegex(RuntimeError, "zero CLI launches"):
                    sandbox.capture_default(["fake-agent"])
                spawn.assert_not_called()

    def test_capture_default_uses_a_fresh_default_state_instance(self):
        with tempfile.TemporaryDirectory() as root:
            sandbox = h.Sandbox(root, [], 54321)
            sandbox.proven = True
            seen = {}

            def fake_prove(self, port):
                self.proven = True
                return {"exit": 0, "output": ""}

            def fake_capture(self, command, timeout=10):
                seen["root"] = str(self.root)
                seen["home"] = str(self.home)
                seen["command"] = list(command)
                return {"exit": 0, "output": "fixture-version"}

            with patch.object(h.Sandbox, "prove", fake_prove), \
                    patch.object(h.Sandbox, "capture", fake_capture):
                result = sandbox.capture_default(["fake-agent", "--version"])
            self.assertEqual(result["output"], "fixture-version")
            self.assertEqual(result["instance"], "fresh_default")
            self.assertEqual(seen["command"], ["fake-agent", "--version"])
            self.assertNotEqual(seen["root"], str(sandbox.root))
            self.assertNotEqual(seen["home"], str(sandbox.home))

    def test_field_evidence_schema_never_claims_a_proven_field(self):
        entry = h.field_evidence("permission", "never ask", "2.4.1", "manual", "never ask",
                                  True, True, [])
        self.assertEqual(entry["field"], "permission")
        self.assertEqual(entry["target"], "never ask")
        self.assertEqual(entry["version"], "2.4.1")
        self.assertEqual(entry["before"], "manual")
        self.assertEqual(entry["after"], "never ask")
        self.assertTrue(entry["second_instance_unchanged"])
        self.assertTrue(entry["fresh_default_unchanged"])
        self.assertEqual(entry["config_diff"], [])
        self.assertEqual(entry["field_effect"], "not_proven")
        self.assertEqual(set(entry), {"field", "target", "version", "before", "after",
                                       "second_instance_unchanged", "fresh_default_unchanged",
                                       "config_diff", "field_effect"})

    def test_field_evidence_keeps_unknown_as_json_null(self):
        entry = h.field_evidence("permission", "never ask", "2.4.1", "manual", "never ask",
                                  None, None, [])
        self.assertIsNone(entry["second_instance_unchanged"])
        self.assertIsNone(entry["fresh_default_unchanged"])
        encoded = json.loads(json.dumps(entry))
        self.assertIsNone(encoded["second_instance_unchanged"])
        self.assertIsNone(encoded["fresh_default_unchanged"])
        self.assertIn("null", json.dumps(entry))

    def test_field_evidence_rejects_non_boolean_observations(self):
        with self.assertRaises(TypeError):
            h.field_evidence("permission", "never ask", "2.4.1", "manual", "never ask",
                              "yes", True, [])
        with self.assertRaises(TypeError):
            h.field_evidence("permission", "never ask", "2.4.1", "manual", "never ask",
                              True, 0, [])

    def test_config_diff_lists_only_changed_fixture_paths(self):
        before = {"a": "h1", "b": "h2"}
        after = {"a": "h1", "b": "h3", "c": "h4"}
        diff = h.config_diff(before, after)
        self.assertEqual([entry["path"] for entry in diff], ["b", "c"])
        self.assertEqual(diff[0]["before"], "h2")
        self.assertEqual(diff[0]["after"], "h3")

    def test_version_fingerprint_ignores_random_paths_in_crash_output(self):
        crashed = {"exit": -5, "output": "================================\nBun v1.4.4 (/tmp/run-abc123)"}
        again = {"exit": -5, "output": "================================\nBun v1.4.4 (/tmp/run-xyz789)"}
        self.assertEqual(h.version_fingerprint(crashed), h.version_fingerprint(again))
        self.assertEqual(h.version_fingerprint(crashed)["exit"], -5)
        self.assertNotEqual(h.version_fingerprint(crashed),
                            h.version_fingerprint({"exit": 0, "output": "2.5.0"}))


class KimiFieldEvidence(unittest.TestCase):
    """Kimi 字段验收的判据（2026-11-06 复核轮）。

    这些是「能不能算 proven」的**判据本身** —— 它们必须自己站得住,
    否则真机跑出来的 proven 结论没有意义。
    """

    def test_config_allowlist_only_permits_known_log_and_cache_artifacts(self):
        allowed = [".kimi-code/logs/kimi-code.log", ".kimi-code/cache/query-store/x.json",
                   ".kimi-code/telemetry/failed_abc.jsonl",
                   ".kimi-code/user-history/abc.jsonl",
                   ".kimi-code/sessions/.index-cache/scan.json"]
        self.assertEqual(h.kimi_config_allowlist_violations(
            [{"path": path} for path in allowed]), [])
        # 已知易变目标的原子写临时文件(CLI 写临时文件 + rename)。
        self.assertEqual(h.kimi_config_allowlist_violations(
            [{"path": ".kimi-code/projects.json.tmp.64037.a10b26a8"}]), [])
        self.assertEqual(h.kimi_config_allowlist_violations(
            [{"path": ".kimi-code/.projects-write-lock.tmp.64037.a10b26a8"}]), [])
        # 配置面(哪怕是默认键所在处)一律算「未声明变化」。
        for path in [".kimi-code/config.toml", ".kimi-code/tui.toml",
                     ".kimi-code/projects.json", ".kimi-code/settings.json",
                     # 全局默认被写时的原子写临时文件**不在**白名单里。
                     ".kimi-code/config.toml.tmp.64037.a10b26a8"]:
            self.assertEqual(h.kimi_config_allowlist_violations([{"path": path}]), [path])

    def test_stable_manifest_normalizes_only_the_project_registry_timestamp(self):
        with tempfile.TemporaryDirectory() as root:
            registry = Path(root) / ".kimi-code"
            registry.mkdir(parents=True)
            path = registry / "projects.json"
            first = {"schema_version": 2,
                     "projects": {"wd_x": {"root": "/tmp/x", "name": "x",
                                           "created_at": "2026-11-05T00:00:00.000Z",
                                           "last_opened_at": "2026-11-05T00:00:01.000Z"}},
                     "deleted_project_ids": [], "idempotency_keys": {}}
            second = json.loads(json.dumps(first))
            second["projects"]["wd_x"]["last_opened_at"] = "2026-11-05T00:09:09.000Z"
            path.write_text(json.dumps(first))
            before = h.kimi_stable_manifest(root)
            path.write_text(json.dumps(second))
            after = h.kimi_stable_manifest(root)
            self.assertEqual(before[".kimi-code/projects.json"],
                             after[".kimi-code/projects.json"],
                             "只刷新 last_opened_at 不算配置变化")
            # 其它字段变了就必须算变化。
            second["projects"]["wd_x"]["name"] = "y"
            path.write_text(json.dumps(second))
            changed = h.kimi_stable_manifest(root)
            self.assertNotEqual(before[".kimi-code/projects.json"],
                                changed[".kimi-code/projects.json"])

    def test_observation_of_a_dead_session_is_unknown(self):
        class Dead:
            class proc:
                @staticmethod
                def poll():
                    return 0
            @staticmethod
            def current_frame():
                raise AssertionError("进程已退出时不得读帧")
        self.assertIsNone(h.kimi_observation(Dead(), h.kimi_permission_status))

    def test_effort_row_reads_the_current_level_and_the_order(self):
        frame = ("  Select thinking effort\n"
                 "  ←→ switch · Enter select · Alt+S session-only · Esc cancel\n"
                 " \n"
                 "     Off      Minimal      Low      Medium    [ High ]    Xhigh      Max\n")
        current, order = h.kimi_effort_row(frame)
        self.assertEqual(current, "high")
        self.assertEqual(order, ["off", "minimal", "low", "medium", "high", "xhigh", "max"])

    def test_permission_status_reads_the_badge_or_falls_back_to_manual(self):
        badge = " Never Ask  live-a thinking: high  …/tmp/work  /init: generate AGENTS.md"
        manual = " live-a thinking: high  …/tmp/work  /init: generate AGENTS.md"
        plan = " plan  live-a  …/tmp/work  /goal for multi-step work"
        self.assertEqual(h.kimi_permission_status(badge), "never ask")
        self.assertEqual(h.kimi_permission_status(manual), "manual")
        self.assertEqual(h.kimi_permission_status(plan), "plan")
        # 状态栏不在屏上 → 未知(None),不是「manual」。
        self.assertIsNone(h.kimi_permission_status("  │ >  \n"))
        self.assertEqual(h.kimi_thinking_status(manual), "high")
        self.assertIsNone(h.kimi_thinking_status(" live-a  …/tmp/work  tip"))


class OpencodeModelEvidence(unittest.TestCase):
    """OpenCode 模型字段的段级重试纪律(2026-11-06 fix round 1)。

    只有「没观测到 / 实例没就绪 / 异常」可以重试;**已观测到的矛盾**
    (并发实例变了 / 配置被写 / 目标或当前项证据对不上)不得被下一轮覆盖,
    而且**任何一轮的矛盾都阻止 proven**。
    """

    def _entry(self, **overrides):
        """**已观测**的一轮(字段都拿到了值)。"""
        entry = {
            "field": "model", "target": "mock/live-b",
            "anchor": "isolated mock (live-b)", "version": "1.19.5",
            "before": "isolated mock (live-a) isolated mock",
            "after": "isolated mock (live-b) isolated mock",
            "second_instance_before": "isolated mock (live-a) isolated mock",
            "second_instance_after": "isolated mock (live-a) isolated mock",
            "second_instance_unchanged": True,
            "fresh_default_status": "isolated mock (live-a) isolated mock",
            "fresh_default_unchanged": True,
            "focus_row": 19, "current_marker_row": 19,
            "current_marker_is_target": True,
            "config_diff": [], "config_allowlist_violations": [],
            "default_writes": [], "opencode_json_unchanged": True,
            "baseline_entries": 14, "field_effect": "proven", "error": None,
        }
        entry.update(overrides)
        return entry

    def _initial_entry(self, **overrides):
        """**未观测**的一轮 —— 与生产同形(初值 None,不是 False)。

        `current_marker_is_target` 初值必须是 None:False 的语义是
        「**观测到**落在别的行」,拿它当初值会把「没观测到」当矛盾,
        段级重试就永远不可达(2026-11-06 终审 I-2)。
        """
        # **直接取生产的初值工厂** —— 测试 entry 与生产同形,不会各自
        # 漂移出一份「看着像、其实不是」的形状。
        entry = h.opencode_model_initial_result("mock/live-b")
        entry["error"] = None
        entry.update(overrides)
        return entry

    def test_fixture_projects_thinking_variants_in_object_form(self):
        with tempfile.TemporaryDirectory() as root:
            sandbox = h.Sandbox(root, [], 19737)
            path = sandbox.home / ".config/opencode/opencode.json"
            payload = json.loads(path.read_text())
            model = payload["provider"]["mock"]["models"]["live-a"]
            self.assertEqual(model.get("options"), {"reasoningEffort": "high"})
            self.assertEqual(
                list(model.get("variants", {})), ["high", "low", "max", "medium", "xhigh"])
            for level, variant in model.get("variants", {}).items():
                self.assertEqual(variant, {"settings": {"reasoningEffort": level}})

    def test_select_model_commits_default_variant_follow_up(self):
        """模型提交后的 Default variant 也必须提交并关闭，不能遗留弹层。"""
        def frame(text, rows, focus=None):
            styles = []
            for row in rows:
                background = 216 if row == focus else 233
                styles.append({"row": row, "start": 0, "end": 40,
                               "text": text.split("\n")[row], "bg": background})
            return h.Frame(text, styles, b"")

        model = frame(
            "Select model\nSearch\n● isolated mock (live-a)\nisolated mock (live-b)",
            range(4), focus=3)
        variant = frame(
            "Select variant                                   esc\n\nSearch\n\nDefault\nhigh\nlow\nmax\nmedium\nxhigh",
            range(10), focus=4)
        closed = h.Frame("Build · isolated mock (live-b) isolated mock", [], b"")

        class Session:
            def __init__(self):
                self.enters = 0

            def send_text(self, _text):
                return None

            def pump(self, _timeout):
                return None

            def send_key(self, key):
                if key == "enter":
                    self.enters += 1

            def current_frame(self):
                if self.enters == 1:
                    return model
                if self.enters == 2:
                    return variant
                return closed

        session = Session()
        frame, error, _evidence = h.opencode_select_model(session, "isolated mock (live-b)")
        self.assertIsNone(error)
        self.assertEqual(session.enters, 3)
        self.assertEqual(frame.text, closed.text)

    def test_reopen_picker_waits_for_delayed_modal(self):
        """Enter 后弹层延迟渲染时，必须继续读取到当前模型标记。"""
        idle = h.Frame("agent ready", [], b"")
        modal = h.Frame(
            "Select Models\n● isolated mock (live-b)",
            [
                {"row": 0, "start": 0, "end": 40, "text": "Select Models", "bg": 233},
                {"row": 1, "start": 0, "end": 40, "text": "● isolated mock (live-b)", "bg": 233},
            ],
            b"",
        )

        class DelayedSession:
            def __init__(self):
                self.pumps = 0
                self.entered = False

            def send_text(self, _text):
                return None

            def send_key(self, key):
                if key == "enter":
                    self.entered = True

            def pump(self, _timeout):
                self.pumps += 1

            def current_frame(self):
                return modal if self.entered and self.pumps >= 3 else idle

        frame = h.opencode_reopen_picker(DelayedSession())
        modal_evidence = h.opencode_modal(frame)
        self.assertIsNotNone(modal_evidence)
        rows = h.opencode_modal_rows(frame, modal_evidence)
        self.assertEqual(h.opencode_current_marker_row(frame, modal_evidence, rows), 1)

    def test_observed_contradictions_are_not_retryable(self):
        contradictions = [
            {"second_instance_unchanged": False},
            {"fresh_default_unchanged": False},
            {"opencode_json_unchanged": False},
            {"config_allowlist_violations": [".config/opencode/opencode.json"]},
            {"default_writes": [".config/opencode/opencode.json"]},
            {"current_marker_is_target": False},
            {"after": "isolated mock (live-a) isolated mock"},
        ]
        for overrides in contradictions:
            entry = self._entry(**overrides)
            self.assertIsNotNone(h.opencode_contradiction(entry), overrides)
            self.assertFalse(h.opencode_retryable(entry), overrides)

    def test_unobserved_outcomes_are_retryable(self):
        unobserved = [
            {"field_effect": "not_proven", "error": "observation_failed: OSError"},
            {"field_effect": "not_proven", "error": "instance_a_not_ready"},
            {"field_effect": "not_proven", "error": None, "after": None},
            {"field_effect": "not_proven", "error": None, "current_marker_is_target": None},
            {"field_effect": "not_proven", "error": None, "second_instance_unchanged": None},
        ]
        for overrides in unobserved:
            entry = self._entry(**overrides)
            self.assertIsNone(h.opencode_contradiction(entry), overrides)
            self.assertTrue(h.opencode_retryable(entry), overrides)

    def test_unobserved_initial_state_is_not_a_contradiction(self):
        """**未观测**的一轮(生产同形:初值 None)⇒ 不是矛盾、可重试。

        初值若写成 False,`opencode_contradiction` 会把「没观测到当前项
        证据」当成「观测到矛盾」⇒ 段级重试永远不可达。
        """
        entry = self._initial_entry(error="observation_failed: OSError")
        self.assertIsNone(entry["current_marker_is_target"])
        self.assertIsNone(h.opencode_contradiction(entry))
        self.assertTrue(h.opencode_retryable(entry))

    def test_observed_marker_on_another_row_is_a_contradiction(self):
        """**观测到**当前项标记落在别的行 ⇒ 矛盾、不可重试。"""
        entry = self._initial_entry(
            after="isolated mock (live-b) isolated mock",
            focus_row=19, current_marker_row=35,
            current_marker_is_target=False,
            second_instance_unchanged=True,
            fresh_default_unchanged=True,
            opencode_json_unchanged=True,
        )
        self.assertEqual(h.opencode_contradiction(entry), "current_marker_mismatch")
        self.assertFalse(h.opencode_retryable(entry))

    def test_first_round_unobserved_second_round_proven_is_proven(self):
        """第一轮**未观测**、第二轮成功 ⇒ 整段 proven 且 contradictions 为空。

        未观测的一轮不构成矛盾(初值 None)⇒ 允许重试;第二轮拿到全部证据
        ⇒ proven。
        """
        rounds = [
            self._initial_entry(error="observation_failed: OSError"),
            self._entry(),
        ]
        calls = []

        def fake(command, port, roots):
            calls.append(1)
            return rounds[min(len(calls) - 1, len(rounds) - 1)]

        with patch.object(h, "opencode_model_evidence", fake):
            section = h.opencode_model_section(["opencode"], 1234, [])
        self.assertEqual(len(calls), 2, "an unobserved round must be retried once")
        self.assertEqual(section["field_effect"], "proven")
        target = section["targets"][0]
        self.assertEqual(target["contradictions"], [])
        self.assertIsNone(target["attempts"][0]["contradiction"])

    def test_a_contradiction_in_any_attempt_blocks_proven(self):
        """第一轮矛盾 + 第二轮成功 ⇒ 仍然 not_proven(矛盾不能被覆盖)。"""
        rounds = [
            self._entry(field_effect="not_proven", second_instance_unchanged=False,
                        error="evidence_incomplete"),
            self._entry(field_effect="proven"),
        ]
        contradictions = [h.opencode_contradiction(item) for item in rounds]
        self.assertIn("second_instance_changed", contradictions)
        proven = (rounds[-1]["field_effect"] == "proven"
                  and not [item for item in contradictions if item])
        self.assertFalse(proven, "a contradiction in any round must block proven")

    def test_section_keeps_the_attempt_history_and_blocks_proven(self):
        """第二轮出现矛盾 ⇒ 整段 not_proven,且尝试历史可见。

        第一轮是「没观测到」(可重试),第二轮观测到矛盾 —— 矛盾必须
        阻止 proven,并且两轮的事实都留在报告里。
        """
        rounds = [
            self._entry(field_effect="not_proven", error="observation_failed: OSError",
                        after=None),
            self._entry(field_effect="not_proven", second_instance_unchanged=False,
                        error="evidence_incomplete"),
        ]
        calls = []

        def fake(command, port, roots):
            calls.append(1)
            return rounds[min(len(calls) - 1, len(rounds) - 1)]

        with patch.object(h, "opencode_model_evidence", fake):
            section = h.opencode_model_section(["opencode"], 1234, [])
        self.assertEqual(len(calls), 2, "an unobserved round must be retried once")
        self.assertEqual(section["field_effect"], "not_proven",
                         "a contradiction in any round must block proven")
        target = section["targets"][0]
        self.assertEqual(len(target["attempts"]), 2, target.get("attempts"))
        self.assertIn("second_instance_changed", target["contradictions"])
        self.assertEqual(target["attempts"][1]["contradiction"],
                         "second_instance_changed")
        self.assertIsNone(target["attempts"][0]["contradiction"])

    def test_section_retries_only_unobserved_rounds(self):
        """「没观测到」的一轮会被重试;第二轮成功 ⇒ proven(无矛盾)。"""
        rounds = [
            self._entry(field_effect="not_proven", error="observation_failed: OSError",
                        after=None),
            self._entry(field_effect="proven"),
        ]
        calls = []

        def fake(command, port, roots):
            calls.append(1)
            return rounds[min(len(calls) - 1, len(rounds) - 1)]

        with patch.object(h, "opencode_model_evidence", fake):
            section = h.opencode_model_section(["opencode"], 1234, [])
        self.assertEqual(len(calls), 2, "an unobserved round must be retried")
        self.assertEqual(section["field_effect"], "proven")
        self.assertEqual(section["targets"][0]["attempts"][0]["contradiction"], None)

    def test_section_does_not_retry_an_observed_contradiction(self):
        """已观测到的矛盾**不重试**(一次真实矛盾不能被一次成功掩盖)。"""
        rounds = [self._entry(field_effect="not_proven", second_instance_unchanged=False,
                               error="evidence_incomplete")]
        calls = []

        def fake(command, port, roots):
            calls.append(1)
            return rounds[0]

        with patch.object(h, "opencode_model_evidence", fake):
            section = h.opencode_model_section(["opencode"], 1234, [])
        self.assertEqual(len(calls), 1, "a contradiction must not be retried")
        self.assertEqual(section["field_effect"], "not_proven")


class CodexFieldEvidence(unittest.TestCase):
    """Codex 模型字段的真机帧契约（2026-11-06 实测 codex-cli 0.166.0）。"""

    STATUS_FRAME = (
        "/status\n"
        " \n"
        "  >_ OpenAI Codex (v0.166.0)\n"
        " \n"
        "  Model:               isolated mock (live-b) (reasoning medium, summaries auto)\n"
        "  Model provider:      mock\n"
        "  Directory:           /tmp/work\n"
    )

    def test_status_blocks_read_the_model_of_the_last_status_echo(self):
        blocks = h.codex_status_blocks(self.STATUS_FRAME)
        self.assertEqual(blocks, ["isolated mock (live-b)"])
        # composer 里的 `› /status`（输入回显）不是回显行。
        self.assertEqual(h.codex_status_blocks("› /status\n"), [])
        # 斜杠菜单行也不是。
        self.assertEqual(
            h.codex_status_blocks("› /status      show current session configuration\n"), [])
        # 两块时按出现顺序都给出（调用方取最后一块 = 最新）。
        two = self.STATUS_FRAME + self.STATUS_FRAME.replace("live-b", "live-a")
        self.assertEqual(h.codex_status_blocks(two),
                         ["isolated mock (live-b)", "isolated mock (live-a)"])

    def test_status_entries_carry_the_reasoning_level(self):
        """`/status` 块同时给出模型锚点与 reasoning 档位(思考强度的核验来源)。"""
        entries = h.codex_status_entries(self.STATUS_FRAME)
        self.assertEqual(entries, [("isolated mock (live-b)", "medium")])
        # 该版本不展示 reasoning → 档位为 None(核验只能走 picker 兜底)。
        plain = "/status\n  Model:               isolated mock (live-b)\n"
        self.assertEqual(h.codex_status_entries(plain),
                         [("isolated mock (live-b)", None)])

    def test_reasoning_level_keeps_the_anchor_intact(self):
        # 锚点本身以 `)` 结尾 —— 抽档位不能把锚点削掉。
        self.assertEqual(
            h._reasoning_level("isolated mock (live-b) (reasoning high, summaries auto)"),
            "high")
        self.assertEqual(h._reasoning_level("isolated mock (live-b)"), None)
        # 只认 `(reasoning ` 开头的那一段。
        self.assertEqual(h._reasoning_level("model (x) (reasoning xhigh)"), "xhigh")

    def test_reasoning_suffix_is_stripped_without_eating_the_anchor(self):
        # 锚点本身以 `)` 结尾 —— 无脑剥最后一对括号会把锚点削掉。
        self.assertEqual(h._strip_reasoning_suffix("isolated mock (live-b)"),
                         "isolated mock (live-b)")
        self.assertEqual(
            h._strip_reasoning_suffix("isolated mock (live-b) (reasoning medium, summaries auto)"),
            "isolated mock (live-b)")

    def test_model_alias_maps_only_the_known_anchors(self):
        self.assertEqual(h.codex_model_alias("isolated mock (live-b)"), "kaya/live-b")
        self.assertEqual(h.codex_model_alias("isolated mock (live-a)"), "kaya/live-a")
        self.assertIsNone(h.codex_model_alias("some-other-model"))

    def test_codex_starts_without_the_daemon_so_ps_is_never_needed(self):
        """codex 的 pid 托管 app server 要 `ps`（沙箱禁 `process-info*`）→ 必须 `--no-daemon`。"""
        self.assertEqual(h.AGENT_EXTRA_ARGS.get("codex"), ["--no-daemon"])
        for name, args in h.AGENT_EXTRA_ARGS.items():
            self.assertIn(name, ["claude", "kimi", "opencode", "codex"], name)

    def test_catalog_entry_uses_the_alias_as_slug_and_the_full_anchor(self):
        donor = {"slug": "gpt-6-astra", "display_name": "GPT-6-Astra",
                 "base_instructions": "You are a coding agent.",
                 "context_window": 1050000, "max_context_window": 1050000,
                 "input_modalities": ["text", "image"], "shell_type": "unified_exec",
                 "supported_reasoning_levels": [
                     {"effort": "low", "description": "Low donor"},
                     {"effort": "medium", "description": "Medium donor"},
                 ],
                 "default_reasoning_level": "medium"}
        entry = h.codex_catalog_entry(donor, "kaya/live-b", "isolated mock (live-b)", 1,
                                      ["low", "high", "max", "ultra"], "max")
        self.assertEqual([level["effort"] for level in entry["supported_reasoning_levels"]],
                         ["low", "high", "max", "ultra"])
        self.assertEqual(entry["supported_reasoning_levels"][0]["description"], "Low donor")
        self.assertEqual(entry["supported_reasoning_levels"][1]["description"], "high")
        self.assertEqual(entry["default_reasoning_level"], "max")
        self.assertEqual(entry["slug"], "kaya/live-b")
        self.assertEqual(entry["display_name"], "isolated mock (live-b)")
        self.assertEqual(entry["description"], "isolated mock (live-b) (via Kaya)")
        # donor 的其余字段整体克隆（生产侧同口径）。
        self.assertEqual(entry["base_instructions"], "You are a coding agent.")
        self.assertEqual(entry["shell_type"], "unified_exec")
        # 身份字段按 fixture 覆写。
        self.assertEqual(entry["context_window"], 32768)
        self.assertEqual(entry["input_modalities"], ["text"])
        # donor 本身不能被就地改写。
        self.assertEqual(donor["slug"], "gpt-6-astra")

    def test_config_allowlist_only_permits_runtime_state_artifacts(self):
        diff = [{"path": ".codex/state_5.sqlite", "before": "a", "after": "b"},
                {"path": ".codex/sessions/rollout.jsonl", "before": "a", "after": "b"},
                {"path": ".codex/tui-thread-reference-capabilities/01a1bef2-55e5-70b3-b26e-aff34e77532e",
                 "before": None, "after": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"},
                {"path": ".codex/tui-thread-reference-capabilities.evil/config.toml",
                 "before": None, "after": "b"},
                {"path": ".codex/config.toml", "before": "a", "after": "b"},
                {"path": ".codex/other.toml", "before": "a", "after": "b"}]
        violations = h.codex_config_allowlist_violations(diff)
        self.assertIn(".codex/config.toml", violations)
        self.assertIn(".codex/other.toml", violations)
        self.assertIn(".codex/tui-thread-reference-capabilities.evil/config.toml", violations)
        self.assertNotIn(".codex/state_5.sqlite", violations)
        self.assertNotIn(".codex/sessions/rollout.jsonl", violations)
        self.assertNotIn(
            ".codex/tui-thread-reference-capabilities/01a1bef2-55e5-70b3-b26e-aff34e77532e",
            violations)

    def test_model_unchanged_classification_is_three_state(self):
        """模型没变：缺观测 → **未知(None)**；齐全 → bool。

        旧实现是 `tri_state(a is not None and b is not None and a == b)` ——
        and 链永远给 bool，「没观测到」被折成 False（矛盾），报告分不出
        未知与矛盾、重试判据也不再重跑「没测成」的档位。
        """
        # 未知：任一输入缺失。
        self.assertIsNone(h.codex_model_unchanged(None, "kaya/live-a"))
        self.assertIsNone(h.codex_model_unchanged("kaya/live-a", None))
        self.assertIsNone(h.codex_model_unchanged(None, None))
        # 矛盾 / 一致：输入齐全才比较。
        self.assertFalse(h.codex_model_unchanged("kaya/live-a", "kaya/live-b"))
        self.assertTrue(h.codex_model_unchanged("kaya/live-a", "kaya/live-a"))

    def test_second_instance_unchanged_classification_is_three_state(self):
        """并发第二实例没变：缺观测 → **未知(None)**；齐全 → bool。"""
        self.assertIsNone(h.codex_second_instance_unchanged(None, "medium"))
        self.assertIsNone(h.codex_second_instance_unchanged("medium", None))
        self.assertIsNone(h.codex_second_instance_unchanged(None, None))
        self.assertFalse(h.codex_second_instance_unchanged("medium", "high"))
        self.assertTrue(h.codex_second_instance_unchanged("medium", "medium"))

    def test_fresh_default_unchanged_classification_is_three_state(self):
        """全新默认实例没变：缺观测 → **未知(None)**；齐全 → bool。

        比较默认**档位**与默认**模型**两件事；任一输入缺观测 → 未知。
        """
        default = {"model": "kaya/live-a", "reasoning": "medium"}
        # 未知：观测缺失 / 起点缺失 / 观测本身缺字段。
        self.assertIsNone(h.codex_fresh_default_unchanged(None, "medium", "kaya/live-a"))
        self.assertIsNone(h.codex_fresh_default_unchanged(default, None, "kaya/live-a"))
        self.assertIsNone(h.codex_fresh_default_unchanged(default, "medium", None))
        self.assertIsNone(
            h.codex_fresh_default_unchanged({"model": None, "reasoning": None},
                                            "medium", "kaya/live-a"))
        # 矛盾：档位或模型对不上。
        self.assertFalse(h.codex_fresh_default_unchanged(default, "high", "kaya/live-a"))
        self.assertFalse(h.codex_fresh_default_unchanged(default, "medium", "kaya/live-b"))
        # 一致。
        self.assertTrue(h.codex_fresh_default_unchanged(default, "medium", "kaya/live-a"))

    def test_unknown_is_retryable_but_contradiction_is_not(self):
        """重试判据：**未知(None)** 可重试；**明确矛盾(False)** 不得重试。

        「没观测到」不是结论 —— 旧实现把 and 链折出的 False 当矛盾，
        于是「before: null」这类环境症状永远不会被重跑。
        """
        # 「未知」这份结果**由分类器产出**（不是手写的 None）—— 端到端
        # 覆盖「缺观测 → 未知 → 可重试」这条链。
        unknown = {
            "target": "high", "after": "high",
            "model_unchanged": h.tri_state(
                h.codex_model_unchanged(None, "kaya/live-a")),
            "second_instance_unchanged": h.tri_state(
                h.codex_second_instance_unchanged(None, "medium")),
            "fresh_default_unchanged": h.tri_state(
                h.codex_fresh_default_unchanged(None, "medium", "kaya/live-a")),
            "config_allowlist_violations": [], "default_writes": []}
        self.assertIsNone(unknown["model_unchanged"])
        self.assertIsNone(unknown["second_instance_unchanged"])
        self.assertIsNone(unknown["fresh_default_unchanged"])
        self.assertTrue(h._codex_thinking_retryable(unknown))
        # 明确矛盾（False）→ 不重跑。
        for field in ("model_unchanged", "second_instance_unchanged",
                      "fresh_default_unchanged"):
            self.assertFalse(
                h._codex_thinking_retryable(dict(unknown, **{field: False})),
                f"{field} 的明确矛盾不得重试")
        # 观测到档位不是目标 → 不重跑。
        self.assertFalse(h._codex_thinking_retryable(dict(unknown, after="low")))
        # 配置有未声明写入 → 不重跑。
        self.assertFalse(h._codex_thinking_retryable(
            dict(unknown, config_allowlist_violations=[".codex/config.toml"])))
        self.assertFalse(h._codex_thinking_retryable(dict(unknown, default_writes=["x.toml"])))

    def test_report_distinguishes_unknown_from_contradiction(self):
        """live 报告里「未知」是 JSON null、「矛盾」是 false —— 两者可区分。"""
        import json
        unknown = h.tri_state(h.codex_model_unchanged(None, "kaya/live-a"))
        contradiction = h.tri_state(h.codex_model_unchanged("a", "b"))
        self.assertIsNone(unknown)
        self.assertIs(contradiction, False)
        self.assertEqual(json.dumps({"model_unchanged": unknown}),
                         '{"model_unchanged": null}')
        self.assertEqual(json.dumps({"model_unchanged": contradiction}),
                         '{"model_unchanged": false}')

    def test_supported_levels_come_from_the_donor_catalog(self):
        """donor 的 `supported_reasoning_levels` 是对象列表 —— 取 `effort`。"""
        donor = {"slug": "gpt-5.5",
                 "supported_reasoning_levels": [
                     {"effort": "low", "description": "Fast responses"},
                     {"effort": "medium", "description": "Balances"},
                     {"effort": "high", "description": "Greater depth"},
                     {"effort": "xhigh", "description": "Extra high"}]}
        self.assertEqual(h.codex_levels_from_donor(donor),
                         ["low", "medium", "high", "xhigh"])
        # 也兼容纯字符串列表。
        self.assertEqual(
            h.codex_levels_from_donor({"supported_reasoning_levels": ["low"]}), ["low"])
        self.assertEqual(h.codex_levels_from_donor({}), [])

    def test_effort_notice_level_is_exact(self):
        """档位逐字比对:`xhigh` 里**不含** `high`。"""
        line = "• Model changed to kaya/live-a xhigh for this session only"
        self.assertEqual(h.codex_effort_notice_level(line), "xhigh")
        self.assertNotEqual(h.codex_effort_notice_level(line), "high")
        self.assertEqual(
            h.codex_effort_notice_level(
                "• Model changed to kaya/live-a high for this session only"), "high")
        # 不是档位转写的行 → None。
        self.assertIsNone(h.codex_effort_notice_level("• Something else"))
        self.assertIsNone(h.codex_effort_notice_level("• Model changed to kaya/live-a"))

    def test_default_writes_detect_the_global_effort_keys(self):
        """写全局默认档位(`model_reasoning_effort`)同样是 session-only 违规。"""
        with tempfile.TemporaryDirectory() as root:
            codex = Path(root) / ".codex"
            codex.mkdir()
            (codex / "config.toml").write_text(
                'model = "kaya/live-a"\nmodel_reasoning_effort = "high"\n')
            hits = h.codex_default_writes(root, [".codex/config.toml"])
            self.assertEqual(hits, [".codex/config.toml"])

    def test_default_writes_only_look_at_changed_text_config_files(self):
        with tempfile.TemporaryDirectory() as root:
            codex = Path(root) / ".codex"
            codex.mkdir()
            (codex / "config.toml").write_text('model = "kaya/live-a"\n')
            (codex / "profile.toml").write_text('model = "kaya/live-b"\n')
            (codex / "state_5.sqlite").write_bytes(b"model = binary")
            # 未变化的文件不算写入。
            self.assertEqual(h.codex_default_writes(root, []), [])
            # 变化了的配置文件里写了默认模型 → 命中。
            self.assertEqual(h.codex_default_writes(root, [".codex/config.toml"]),
                             [".codex/config.toml"])
            self.assertEqual(h.codex_default_writes(root, [".codex/profile.toml"]),
                             [".codex/profile.toml"])
            # 二进制状态库不扫。
            self.assertEqual(h.codex_default_writes(root, [".codex/state_5.sqlite"]), [])

    def _picker_session(self, frame, idle="  agent ready\n"):
        """假会话:发命令前是空闲画面,Enter 后开出 picker(帧 = frame)。"""

        class FakeSession:
            def __init__(self):
                self.sent = []
                self.opened = False

            def current_frame(self):
                class Frame:
                    text = frame if self.opened else idle
                return Frame()

            def send_text(self, text):
                self.sent.append(text)

            def pump(self, _timeout):
                return True

            def send_key(self, key):
                self.sent.append(key)
                if key == "enter":
                    self.opened = True

            def read_frame(self, timeout=2):
                return self.current_frame()

        return FakeSession()

    def test_picker_row_reads_the_full_anchor_and_the_current_marker(self):
        """实测 0.166.0 的 picker 行形态:序号 + 锚点 + (current) + 描述。"""
        frame = ("  Select Model and Effort\n"
                 " \n"
                 " \n"
                 "  1. isolated mock (live-a)            isolated mock (live-a) (via Kaya)\n"
                 "\u203a 2. isolated mock (live-b) (current)  isolated mock (live-b) (via Kaya)\n"
                 " \n"
                 "  enter select \u00b7 esc back\n")
        session = self._picker_session(frame)
        row, has_current, is_new = h.codex_picker_row(session, "isolated mock (live-b)")
        # 完整行锚点(显示名 + 描述)都在行里,当前标记在同一行。
        self.assertIn("isolated mock (live-b)", row)
        self.assertTrue(has_current)
        # 这一行是**本次新产生**的(基线是空闲画面)。
        self.assertTrue(is_new)
        self.assertIn("/model", session.sent)

    def test_picker_row_rejects_a_row_that_was_already_on_screen(self):
        """旧渲染的目标行(打开前就在屏上)不算新鲜证据。"""
        frame = ("  Select Model and Effort\n"
                 "\u203a 2. isolated mock (live-b) (current)  isolated mock (live-b) (via Kaya)\n"
                 "  enter select \u00b7 esc back\n")
        # 基线里已经有同一行(上一次打开 picker 时的旧渲染)。
        idle = ("  agent ready\n"
                "\u203a 2. isolated mock (live-b) (current)  isolated mock (live-b) (via Kaya)\n")
        session = self._picker_session(frame, idle=idle)
        row, has_current, is_new = h.codex_picker_row(session, "isolated mock (live-b)")
        self.assertIn("isolated mock (live-b)", row)
        self.assertTrue(has_current)
        self.assertFalse(is_new, "旧渲染的目标行不得算新鲜证据")

    def test_picker_row_requires_the_full_anchor_not_a_bare_model_id(self):
        frame = ("  Select Model and Effort\n"
                 "\u203a 2. live-b (current)  live-b (via Kaya)\n"
                 "  enter select \u00b7 esc back\n")
        # 裸 model id 不是完整行锚点 → 不得当成目标行。
        row, has_current, _ = h.codex_picker_row(
            self._picker_session(frame), "isolated mock (live-b)")
        self.assertIsNone(row)
        self.assertFalse(has_current)

    def test_codex_config_writes_the_gateway_alias_not_a_bare_model_id(self):
        with tempfile.TemporaryDirectory() as root:
            sandbox = h.Sandbox(root, [], 54321)
            text = sandbox.codex_config_text()
            self.assertIn('model = "kaya/live-a"', text)
            self.assertIn('model_provider = "mock"', text)
            self.assertNotIn('model = "live-a"', text)
            # 目录指针只由 prepare_codex 写；初始配置不带它（指针指向不存在
            # 的文件会让 codex 起不来）。
            self.assertNotIn("model_catalog_json", text)
            self.assertIn("model_catalog_json", sandbox.codex_config_text(with_catalog=True))


class CodexPermissionEvidence(unittest.TestCase):
    """Codex `/permissions` picker 的真机帧契约（codex-cli 0.166.0）。"""

    # 实测帧（隔离环境真实打开 `/permissions` 抓取）。
    FRAME = ("  Update Model Permissions\n"
             " \n"
             " \n"
             "› 1. Ask for approval  Read and edit workspace files and run commands, with approval required for internet access or edits outside the workspace\n"
             "  2. Approve for me    Only ask for actions detected as potentially unsafe\n"
             "  3. Full Access       Use with caution: Codex can edit files outside this workspace and access the internet without approval\n"
             "  4. Read Only         Read workspace files, with approval required for edits or internet access\n"
             " \n"
             "  enter select · esc back\n")

    def test_rows_carry_the_measured_labels_and_focus(self):
        rows = h.codex_permission_rows(self.FRAME)
        self.assertEqual(
            [row[0] for row in rows],
            ["Ask for approval", "Approve for me", "Full Access", "Read Only"],
        )
        # 焦点在第一行（实测 `›`）。
        self.assertEqual(h.codex_permission_focus_index(rows), 0)

    def test_target_index_requires_a_unique_row(self):
        rows = h.codex_permission_rows(self.FRAME)
        self.assertEqual(h.codex_permission_target_index(rows, "Read Only"), 3)
        # 上游把 preset `auto` 渲染成两行 —— 命中两行就不认。
        duplicated = h.codex_permission_rows(
            self.FRAME.replace("  2. Approve for me    ",
                                "› 1. Ask for approval  "))
        self.assertIsNone(h.codex_permission_target_index(duplicated, "Ask for approval"))
        # 找不到 → 也不认。
        self.assertIsNone(h.codex_permission_target_index(rows, "Auto"))

    def test_only_the_last_title_render_is_the_picker_region(self):
        """屏上留着旧渲染时,只认**最后一次**标题之后的区域。"""
        frame = ("  Update Model Permissions\n"
                 "  4. Read Only         old render\n"
                 " \n"
                 "  Update Model Permissions\n"
                 "› 1. Ask for approval  new render\n"
                 "  enter select · esc back\n")
        rows = h.codex_permission_rows(frame)
        self.assertEqual([row[0] for row in rows], ["Ask for approval"])

    def test_status_values_read_the_permissions_line_of_the_last_block(self):
        text = ("/status\n"
                "  Model:               isolated mock (live-a) (reasoning medium, summaries auto)\n"
                "  Permissions:         Workspace (granular)\n"
                "/status\n"
                "  Model:               isolated mock (live-a) (reasoning medium, summaries auto)\n"
                "  Permissions:         Read Only (Ask for approval)\n")
        self.assertEqual(
            h.codex_permission_status_values(text),
            ["Workspace (granular)", "Read Only (Ask for approval)"],
        )
        # composer 里的输入回显不是回显行 → 不构成一个块。
        echoed = "› /status\n  Permissions:         Read Only (Ask for approval)\n"
        self.assertEqual(h.codex_permission_status_values(echoed), [])

    def test_permission_default_writes_detect_the_global_permission_keys(self):
        with tempfile.TemporaryDirectory() as root:
            config = Path(root) / "config.toml"
            config.write_text('approval_policy = "never"\n')
            self.assertEqual(
                h.codex_permission_default_writes(root, ["config.toml"]),
                ["config.toml"],
            )
            config.write_text('model = "kaya/live-a"\n')
            self.assertEqual(h.codex_permission_default_writes(root, ["config.toml"]), [])

    def test_preset_table_matches_the_upstream_approval_presets(self):
        """内部值 → (picker 标签, `/status` 权限值)与上游 codex 源码一致。"""
        self.assertEqual(
            h.CODEX_PERMISSION_PRESETS,
            (
                ("auto", "Ask for approval", "Workspace (Ask for approval)"),
                ("read only", "Read Only", "Read Only (Ask for approval)"),
            ),
        )

    def test_apply_permission_uses_closed_thread_scoped_commands(self):
        class FakeSession:
            def __init__(self, label):
                self.label = label
                self.writes = []

            def send_text(self, text):
                self.writes.append(text)

            def pump(self, _timeout):
                return True

            def send_key(self, _key):
                return None

            def current_frame(self):
                return type("Frame", (), {"text": ""})()

            def read_frame(self, timeout=2):
                text = f"• Permission selection requested: {self.label}"
                return type("Frame", (), {"text": text})()

        for label, command in (
                ("Read Only", "/permissions :read-only"),
                ("Ask for approval", "/permissions :workspace --reviewer=user")):
            session = FakeSession(label)
            submitted, error = h.codex_apply_permission(session, label, timeout=0.01)
            self.assertIsNone(error)
            self.assertEqual(submitted, label)
            self.assertEqual(session.writes, [command])

    def test_retryable_distinguishes_unknown_from_contradiction(self):
        """「没观测到」可重试；「观测到了矛盾」不得重跑。"""
        unknown = {"expected": "Read Only (Ask for approval)", "after": None,
                   "second_instance_unchanged": None,
                   "fresh_default_unchanged": None}
        self.assertTrue(h._codex_permission_retryable(unknown))
        # 观测到的值不是目标 → 矛盾 → 不得重跑。
        contradiction = dict(unknown, after="Workspace (granular)")
        self.assertFalse(h._codex_permission_retryable(contradiction))
        # 并发 B 变了 / 全新默认变了 / 有未声明写入 → 矛盾。
        self.assertFalse(h._codex_permission_retryable(
            dict(unknown, second_instance_unchanged=False)))
        self.assertFalse(h._codex_permission_retryable(
            dict(unknown, fresh_default_unchanged=False)))
        self.assertFalse(h._codex_permission_retryable(
            dict(unknown, config_allowlist_violations=["config.toml"])))
        self.assertFalse(h._codex_permission_retryable(
            dict(unknown, permission_default_writes=["config.toml"])))
        # 观测到了目标值 → 没有矛盾（成功与否由别的判据决定）。
        self.assertTrue(h._codex_permission_retryable(
            dict(unknown, after="Read Only (Ask for approval)")))

    def test_retryable_rejects_a_global_write(self):
        """**全局写入**绝不能被第二次运行洗掉 → 不可重试。"""
        base = {"expected": "Read Only (Ask for approval)",
                "after": "Read Only (Ask for approval)",
                "config_toml_unchanged": False}
        self.assertFalse(h._codex_permission_retryable(base))
        # 未知(None)仍然可重试。
        self.assertTrue(h._codex_permission_retryable(
            dict(base, config_toml_unchanged=None)))

    def test_retryable_rejects_a_wrong_round_trip_leg(self):
        """往返的某一段不是期望值 → 矛盾 → 不可重试。"""
        base = {"expected": "Read Only (Ask for approval)",
                "picker_label": "Read Only",
                "after": "Read Only (Ask for approval)"}
        # 第一段必须是**另一个** preset。
        self.assertFalse(h._codex_permission_retryable(
            dict(base, round_trip=["Read Only (Ask for approval)",
                                   "Read Only (Ask for approval)"])))
        # 第二段必须回到目标。
        self.assertFalse(h._codex_permission_retryable(
            dict(base, round_trip=["Workspace (Ask for approval)",
                                   "Workspace (granular)"])))
        # 未观测到(None)仍可重试。
        self.assertTrue(h._codex_permission_retryable(
            dict(base, round_trip=[None, None])))
        self.assertTrue(h._codex_permission_retryable(
            dict(base, round_trip=["Workspace (Ask for approval)", None])))

    def test_retryable_rejects_a_target_row_without_the_current_marker(self):
        """目标行**找到了**却没有 `(current)` → 矛盾 → 不可重试。"""
        base = {"expected": "Read Only (Ask for approval)",
                "after": "Read Only (Ask for approval)"}
        self.assertFalse(h._codex_permission_retryable(
            dict(base, picker_row="4. Read Only         Read workspace files…",
                 picker_current_present=False)))
        # 目标行**没观测到**(None)仍可重试。
        self.assertTrue(h._codex_permission_retryable(
            dict(base, picker_row=None, picker_current_present=False)))

    def test_picker_row_waits_for_the_rows_after_the_title(self):
        """标题先出、四行后出 → 必须继续读,拿到目标行与当前标记。"""
        title_only = ("  Update Model Permissions\n"
                      " \n"
                      "  enter select · esc back\n")
        full = CodexPermissionEvidence.FRAME.replace(
            "› 1. Ask for approval",
            "  1. Ask for approval")
        full = full.replace(
            "  4. Read Only         Read workspace files, with approval required for edits or internet access",
            "› 4. Read Only (current)  Read workspace files, with approval required for edits or internet access")

        class FakeSession:
            def __init__(self):
                self.reads = 0

            def current_frame(self):
                class Frame:
                    text = "  agent ready\n"
                return Frame()

            def send_text(self, _text):
                return None

            def pump(self, _timeout):
                return True

            def send_key(self, _key):
                return None

            def read_frame(self, timeout=2):
                self.reads += 1
                frame_text = title_only if self.reads == 1 else full
                frame = type("Frame", (), {"text": frame_text})()
                return frame

        session = FakeSession()
        row, has_current = h.codex_permission_picker_row(session, "Read Only")
        self.assertIsNotNone(row, "标题先出时必须继续读到四行")
        self.assertIn("Read Only", row)
        self.assertTrue(has_current)
        self.assertGreaterEqual(session.reads, 2, "第一帧只有标题时不能就此收手")


class StyleCoalescing(unittest.TestCase):
    """样式合并的**纯 Python**契约（不需要 node / @xterm/headless）。

    分工：`scripts/native-headless-renderer.test.mjs`（JS 门禁）锁**渲染器
    的原始逐格输出**；这里锁**Python 侧把逐格合并成连续同背景区间**的那一
    层 —— 它是焦点证据的关键桥接（弹层本体一段、焦点行一段）。

    此前这一层只在带渲染器的用例里被间接覆盖，而那些用例在**没有
    node_modules 的 Rust CI 腿**会被跳过 —— 合并逻辑在 CI 上是盲的。
    这里的用例不依赖渲染器，任何环境都能跑。
    """

    @staticmethod
    def cells(row, start, text, bg):
        return [{"row": row, "start": start + index, "end": start + index + 1,
                 "text": character, "bg": bg}
                for index, character in enumerate(text)]

    def test_same_row_same_background_merges_into_one_span(self):
        merged = h._coalesce_styles(self.cells(3, 0, "abc", 2))
        self.assertEqual(merged, [{"row": 3, "start": 0, "end": 3, "text": "abc", "bg": 2}])

    def test_different_rows_never_merge(self):
        merged = h._coalesce_styles(self.cells(3, 0, "ab", 2) + self.cells(4, 0, "ab", 2))
        self.assertEqual([(item["row"], item["start"], item["end"]) for item in merged],
                         [(3, 0, 2), (4, 0, 2)])

    def test_different_backgrounds_on_one_row_never_merge(self):
        # 焦点行被弹层背景切成三段(233 / 216 / 233)—— 真机形态。
        merged = h._coalesce_styles(
            self.cells(19, 50, "a", 233) + self.cells(19, 51, "bc", 216)
            + self.cells(19, 53, "d", 233))
        self.assertEqual([(item["start"], item["end"], item["bg"]) for item in merged],
                         [(50, 51, 233), (51, 53, 216), (53, 54, 233)])

    def test_a_gap_between_cells_never_merges(self):
        # 中间断了一格(不是连续区间)—— 不能并成一段。
        merged = h._coalesce_styles(self.cells(3, 0, "a", 2) + self.cells(3, 2, "b", 2))
        self.assertEqual([(item["start"], item["end"]) for item in merged],
                         [(0, 1), (2, 3)])

    def test_modal_body_and_focus_stay_separate_spans(self):
        # 弹层本体(233, 列 50..110)与焦点(216, 列 51..109)在**同一行** ——
        # 焦点证据要求「弹层里恰好一行带非弹层背景」；把两段并成一段就
        # 把焦点抹掉了。
        merged = h._coalesce_styles(
            self.cells(19, 50, "x" * 1, 233) + self.cells(19, 51, "y" * 58, 216)
            + self.cells(19, 109, "z", 233))
        backgrounds = [item["bg"] for item in merged]
        self.assertEqual(backgrounds, [233, 216, 233])
        self.assertEqual([(item["start"], item["end"]) for item in merged],
                         [(50, 51), (51, 109), (109, 110)])

    def test_empty_input_yields_no_spans(self):
        self.assertEqual(h._coalesce_styles([]), [])


class OwnedTempDirs(unittest.TestCase):
    """隔离验收的临时根：所有权 + 有界回收（2026-11-06,Task 8 fix）。"""

    def test_owned_tempdir_is_released_when_the_sandbox_goes_out_of_scope(self):
        owned = h.owned_tempdir("kaya-native-test-")
        path = Path(owned)
        # 沙箱建在**本进程拥有**的根上 ⇒ 沙箱负责回收它（终结器）。
        sandbox = h.Sandbox(owned, [], 54321)
        self.assertTrue(sandbox.owns_root)
        del sandbox
        self.assertFalse(path.exists(), "owned 临时根必须被回收")

    def test_owned_tempdir_is_released_when_the_body_raises(self):
        owned = h.owned_tempdir("kaya-native-test-")
        with self.assertRaises(RuntimeError):
            raise RuntimeError("boom")
        h.reclaim_owned_tempdirs()
        self.assertFalse(Path(owned).exists(), "异常路径也要回收 owned 临时根")

    def test_release_never_touches_a_foreign_directory(self):
        # 别的进程 / 别的批次留下的目录：标记里的 pid 不是本进程 ⇒ 绝不删。
        foreign = tempfile.mkdtemp(prefix="kaya-native-foreign-")
        try:
            h._owner_marker(foreign).write_text("999999")
            self.assertFalse(h.release_tempdir(foreign))
            self.assertTrue(Path(foreign).exists(), "非本进程拥有的目录不得被删")
        finally:
            shutil.rmtree(foreign, ignore_errors=True)

    def test_release_never_touches_an_unmarked_directory(self):
        plain = tempfile.mkdtemp(prefix="kaya-native-plain-")
        try:
            self.assertFalse(h.release_tempdir(plain))
            self.assertTrue(Path(plain).exists(), "没有归属标记的目录不得被删")
        finally:
            shutil.rmtree(plain, ignore_errors=True)

    def test_reclaim_only_removes_this_process_directories(self):
        mine = h.owned_tempdir("kaya-native-test-")
        foreign = tempfile.mkdtemp(prefix="kaya-native-foreign-")
        try:
            h._owner_marker(foreign).write_text("999999")
            h.reclaim_owned_tempdirs()
            self.assertFalse(Path(mine).exists(), "本进程的 owned 目录必须被回收")
            self.assertTrue(Path(foreign).exists(), "别的进程的目录必须留着")
        finally:
            shutil.rmtree(foreign, ignore_errors=True)


class SeatbeltPolicyTest(unittest.TestCase):
    """seatbelt_policy 是策略/探针/安装根解析的**单一实现源**(Task 3)。

    桌面 PTY 沙箱闸(isolated_pty_sandbox)与原生 harness 共用这份
    Python 实现;Rust 侧只缓存「已按当前 key 复验」的事实,不重复
    实现任何策略生成逻辑。
    """

    def test_policy_allows_exactly_both_loopback_ports(self):
        with tempfile.TemporaryDirectory() as run:
            text = sandbox_profile(run, ["/tmp/install"], [41001, 41002])
            self.assertIn('(remote tcp "localhost:41001")', text)
            self.assertIn('(remote tcp "localhost:41002")', text)
            self.assertIn('com.apple.FSEvents', text)
            self.assertIn('com.apple.system.opendirectoryd.libinfo', text)
            self.assertNotIn("com.apple.securityd", text)
            self.assertIn('/private/var/db/timezone', text)

    def test_probe_compiles_and_reports_keys(self):
        with tempfile.TemporaryDirectory() as run:
            binary = compile_probe(run)
            self.assertTrue(Path(binary).is_file())

    def test_native_harness_uses_shared_policy_source(self):
        # 迁移不变量:native_harness 的 sandbox_profile / PROBE_SOURCE /
        # installed_commands 必须**就是** seatbelt_policy 的实现,不得是
        # 本地拷贝 —— 桌面 PTY 闸与 harness 跑的是同一份策略生成代码。
        # -I 模式下测试与 harness 各持一份模块对象,身份断言会假阴性;
        # 用实现文件路径判定单一实现源。
        self.assertTrue(
            h.sandbox_profile.__code__.co_filename.endswith("seatbelt_policy.py"),
            h.sandbox_profile.__code__.co_filename)
        self.assertTrue(
            sandbox_profile.__code__.co_filename.endswith("seatbelt_policy.py"),
            sandbox_profile.__code__.co_filename)
        self.assertTrue(
            h.installed_commands.__code__.co_filename.endswith("seatbelt_policy.py"),
            h.installed_commands.__code__.co_filename)
        self.assertEqual(h.PROBE_SOURCE, PROBE_SOURCE)
        self.assertTrue(PROBE_SOURCE.strip().startswith("#include <arpa/inet.h>"))

    def test_verify_empty_ports_is_structured_bad_ports(self):
        # 空端口列表必须 fail-closed 成结构化 bad_ports,不得 IndexError。
        with tempfile.TemporaryDirectory() as run:
            outcome = verify(run, [], [])
        self.assertFalse(outcome["proven"])
        detail = outcome["detail"]
        self.assertEqual(detail["exit"], "bad_ports")
        self.assertIn("output", detail)

    def test_verify_unsupported_os_shape_matches_base(self):
        # BASE prove() 形态逐字回归:unsupported_os 的 detail 恰好只有
        # exit/output 两个键(先探针失败路径,profile 只在探针路径上附加)。
        with tempfile.TemporaryDirectory() as run, \
                patch.object(sys, "platform", "linux"):
            outcome = verify(run, [], [54321])
        self.assertFalse(outcome["proven"])
        self.assertEqual(outcome["detail"], {
            "exit": "unsupported_os",
            "output": "no verified OS sandbox",
        })

    def test_verify_probe_compile_failure_shape_is_structured(self):
        # BASE prove() 形态回归:probe_compile_failed 的 detail 是**结构化**
        # 的编译结果 dict(exit/output),不是字符串。
        with tempfile.TemporaryDirectory() as run:
            def fake_capture(command, timeout):
                if command[0].endswith("clang"):
                    return {"exit": 1, "output": "clang boom"}
                return {"exit": 0, "output": "{}"}

            with patch.object(sys, "platform", "darwin"), \
                    patch.dict(verify.__globals__, {"_capture": fake_capture}):
                outcome = verify(run, [], [54321])
        self.assertFalse(outcome["proven"])
        self.assertEqual(outcome["detail"]["exit"], "probe_compile_failed")
        self.assertEqual(outcome["detail"]["detail"],
                         {"exit": 1, "output": "clang boom"})

    def test_verify_canary_stays_outside_the_readable_run_root(self):
        # 回归(2026-11-10 桌面验收真实失败):隔离 run 把 TMPDIR 指到 run
        # root 之内(沙箱内可读可写,PTY/Agent 需要可写临时目录)。canary
        # 若跟随 TMPDIR 落在**可读子树**里,探针的「外部读/写必须 EPERM」
        # 断言必然失败 → proven=false → sandbox_unavailable → 零 PTY
        #(桌面验收表现为 pane session 永远不 ready,Agent 起不来)。
        # canary 必须始终在可读子树之外。
        with tempfile.TemporaryDirectory() as run:
            inner = Path(run) / "inner"
            inner.mkdir()
            seen = []

            def fake_capture(command, timeout):
                if command[0].endswith("clang"):
                    return {"exit": 0, "output": ""}
                seen.append(command)
                return {"exit": 0, "output": "{}"}

            # tempfile 会缓存 gettempdir() 的结果:必须清缓存,否则 TMPDIR
            # 的改动不生效,本用例就测不到真实路径。
            with patch.dict(os.environ, {"TMPDIR": str(inner)}), \
                    patch.object(tempfile, "tempdir", None), \
                    patch.object(sys, "platform", "darwin"), \
                    patch.dict(verify.__globals__, {"_capture": fake_capture}):
                outcome = verify(run, [], [54321])

            self.assertTrue(outcome["proven"], outcome)
            self.assertTrue(seen, "probe must run")
            canary = Path(seen[0][-1])
            resolved_run = Path(run).resolve()
            resolved_canary = canary.resolve()
            self.assertFalse(
                resolved_canary == resolved_run or resolved_run in resolved_canary.parents,
                f"canary must not live inside the readable run root: {canary}",
            )

    def test_harness_prove_unsupported_os_shape_matches_base(self):
        # harness 报告兼容性:prove() 在 unsupported_os 下逐字保持 BASE
        # 返回形态(经 seatbelt_policy.verify 透传,不得多键/缺键)。
        with tempfile.TemporaryDirectory() as root, \
                patch.object(sys, "platform", "linux"):
            sandbox = h.Sandbox(root, [], 54321)
            result = sandbox.prove(54321)
        self.assertEqual(result, {
            "exit": "unsupported_os",
            "output": "no verified OS sandbox",
        })
        self.assertFalse(sandbox.proven)

    @unittest.skipUnless(sys.platform == "darwin" and Path("/usr/bin/sandbox-exec").is_file(),
                         "macOS sandbox only")
    def test_verify_repeated_runs_do_not_leak_fds(self):
        # mkstemp 的 canary fd 必须立即关闭:反复 verify 后 /dev/fd 计数
        # 保持稳定(每个 run 都新建+清理 canary,泄漏会单调增长)。
        with tempfile.TemporaryDirectory() as run:
            def fd_count():
                return len(os.listdir("/dev/fd"))

            first = None
            for _ in range(3):
                outcome = verify(run, [], [54321])
                self.assertTrue(outcome["proven"], outcome)
                current = fd_count()
                if first is None:
                    first = current
                else:
                    self.assertEqual(current, first,
                                     f"verify 泄漏 fd:{first} -> {current}")

    def test_cli_empty_ports_fail_closed(self):
        # CLI 空端口:结构化 bad_ports + 非零退出,绝不 proven。
        with tempfile.TemporaryDirectory() as run:
            result = subprocess.run(
                [sys.executable, str(Path(__file__).with_name("seatbelt_policy.py")),
                 "verify", "--root", run, "--installs", "", "--ports", ""],
                capture_output=True, text=True, timeout=60)
        self.assertNotEqual(result.returncode, 0)
        outcome = json.loads(result.stdout)
        self.assertFalse(outcome["proven"])
        self.assertEqual(outcome["detail"]["exit"], "bad_ports")

    def test_quoted_rejects_forbidden_path_characters(self):
        self.assertEqual(quoted("/tmp/clean-dir"), '"/tmp/clean-dir"')
        for bad in ('"', "\\", "\n", "\r", "\0"):
            with self.subTest(char=repr(bad)):
                with self.assertRaises(ValueError):
                    quoted(f"/tmp/bad{bad}dir")

    def test_sandbox_profile_rejects_forbidden_characters_in_run_and_installs(self):
        with tempfile.TemporaryDirectory() as run:
            for bad in ('"', "\\", "\n", "\r", "\0"):
                with self.subTest(target="run", char=repr(bad)):
                    with self.assertRaises(ValueError):
                        sandbox_profile(f"{run}/bad{bad}run", [], [54321])
                with self.subTest(target="installs", char=repr(bad)):
                    with self.assertRaises(ValueError):
                        sandbox_profile(run, [f"/tmp/bad{bad}install"], [54321])

    def test_verify_rejects_forbidden_characters_in_run_and_installs_fail_closed(self):
        with tempfile.TemporaryDirectory() as base:
            valid_run = Path(base) / "valid-run"
            valid_run.mkdir()
            for bad in ('"', "\\", "\n", "\r", "\0"):
                bad_run = f"{base}/bad{bad}run"
                with self.subTest(target="run", char=repr(bad)):
                    with patch.dict(verify.__globals__, {"_capture": self._fail_if_called}):
                        outcome = verify(bad_run, [], [54321])
                    self.assertFalse(outcome["proven"])
                    self.assertEqual(outcome["detail"]["exit"], "invalid_path")
                    self.assertIn("output", outcome["detail"])
                    if bad != "\0":
                        self.assertFalse(Path(bad_run).exists())
                bad_install = f"/tmp/bad{bad}install"
                with self.subTest(target="installs", char=repr(bad)):
                    with patch.dict(verify.__globals__, {"_capture": self._fail_if_called}):
                        outcome = verify(str(valid_run), [bad_install], [54321])
                    self.assertFalse(outcome["proven"])
                    self.assertEqual(outcome["detail"]["exit"], "invalid_path")
                    self.assertIn("output", outcome["detail"])
                    self.assertFalse((valid_run / "policy.sb").exists())

    def test_cli_invalid_path_fails_closed(self):
        with tempfile.TemporaryDirectory() as run:
            for bad in ('"', "\\", "\n", "\r"):
                with self.subTest(char=repr(bad)):
                    result = subprocess.run(
                        [sys.executable, str(Path(__file__).with_name("seatbelt_policy.py")),
                         "verify", "--root", run, "--installs", f"/tmp/bad{bad}dir", "--ports", "54321"],
                        capture_output=True, text=True, timeout=60)
                    self.assertNotEqual(result.returncode, 0)
                    outcome = json.loads(result.stdout)
                    self.assertFalse(outcome["proven"])
                    self.assertEqual(outcome["detail"]["exit"], "invalid_path")

    @staticmethod
    def _fail_if_called(*_args, **_kwargs):
        raise AssertionError("invalid path must fail closed before compile or sandbox-exec")


if __name__ == "__main__":
    unittest.main()
