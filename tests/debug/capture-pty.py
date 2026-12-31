#!/usr/bin/env python3
"""通用 PTY 捕获驱动(2026-08-21,为 catalog interaction_patterns 实测帧捕获)。

「无实测帧不编」约束下,给 agent 补审批/空闲模式需要真实 PTY 流。本脚本
在 pty 里起任意 TUI CLI,按 steps 时间表喂按键,全程把原始输出字节写进
log;产物用 tests/debug/dump-screen.mjs(@xterm/headless)还原成屏幕文本,
取尾部 ~15 行即 watcher 看到的形态。

用法:
  CAPTURE_CWD=<工作目录> python3 tests/debug/capture-pty.py \
      <log文件> <cols> <rows> <steps.json> -- <cmd...>

steps.json: [[delay_seconds, "要写入的字符串"], ...]
  按顺序:先等 delay 秒,再把字符串(UTF-8,\\r = Enter, = Shift+Tab)
  写入 pty;全部步骤完成后继续读 3 秒收尾,然后 SIGKILL 子进程(不发送
  退出键,最终屏幕保留在菜单/弹窗状态)。

实测记录:
- opencode 审批菜单:项目内 opencode.json 置 {"permission":{"bash":"ask"}},
  steps 发 `run the bash command `ls -la`…\\r`。
- reasonix 审批菜单:`reasonix --permission-mode manual`(auto/ask 对只读
  bash 直放;有效值 manual/ask/auto/acceptEdits/dontAsk/plan/
  bypassPermissions,可用 --permission-mode bogus 骗出取值清单)。

⚠ 安全:log 是捕获会话的**原始 PTY 字节流**,会话中出现的任何敏感内容
(密钥、token、路径)会原样落盘 —— 只对不含敏感信息的会话使用,用完删 log。
SIGKILL 走进程组(子进程先 setpgid),shell 包装器的孙进程也会被一并清理,
不留孤儿。
"""
import json
import os
import pty
import select
import sys
import time
import fcntl
import termios
import struct


def main():
    log_path = sys.argv[1]
    cols = int(sys.argv[2])
    rows = int(sys.argv[3])
    steps_path = sys.argv[4]
    assert sys.argv[5] == "--"
    cmd = sys.argv[6:]

    with open(steps_path) as f:
        steps = json.load(f)

    pid, fd = pty.fork()
    if pid == 0:
        # 独立进程组:退出时 killpg 连 shell 包装器的孙进程一起清
        # (2026-08-21 review:此前只杀直接子进程,孙进程可能成孤儿)。
        os.setpgid(0, 0)
        cwd = os.environ.get("CAPTURE_CWD")
        if cwd:
            os.chdir(cwd)
        os.execvp(cmd[0], cmd)

    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))

    log = open(log_path, "wb")
    deadline_steps = [(time.time() + sum(s[0] for s in steps[: i + 1]), s[1]) for i, s in enumerate(steps)]
    start = time.time()
    idx = 0
    tail_grace = 3.0
    done_at = None
    while True:
        now = time.time()
        if idx < len(deadline_steps) and now - start >= deadline_steps[idx][0] - start:
            # steps 里的  等转义由 json 字符串本身表达,直接 utf-8 编码
            data = deadline_steps[idx][1].encode("utf-8")
            os.write(fd, data)
            idx += 1
            if idx == len(deadline_steps):
                done_at = now
        if done_at is not None and now - done_at > tail_grace:
            break
        r, _, _ = select.select([fd], [], [], 0.1)
        if r:
            try:
                chunk = os.read(fd, 65536)
            except OSError:
                break
            if not chunk:
                break
            log.write(chunk)
            log.flush()
    log.close()
    # 子进程 setpgid(0,0) 后自成进程组(pgid == pid),killpg 连 shell
    # 包装器的孙进程一起清;单杀 pid 会留孤儿(与上方注释对齐)。
    try:
        os.killpg(pid, 9)
    except (ProcessLookupError, PermissionError):
        pass
    os.waitpid(pid, 0)
    print(f"captured {os.path.getsize(log_path)} bytes -> {log_path}")


if __name__ == "__main__":
    main()
