//! 进程 spawn 辅助(Windows 移植 Phase 5 / W1,2026-08-25)。
//!
//! 背景:release 版 kaya 是 `windows_subsystem = "windows"` 的无控制台
//! GUI 进程(src-tauri/src/main.rs)。GUI 父进程裸 `Command::new` 拉起
//! 控制台子系统 exe(powershell / taskkill / npm.cmd …)时,Windows 会为
//! 子进程新建一个**可见控制台窗口**——用户实测 chat 每跑一次 run_shell
//! 就闪一个黑窗。`CREATE_NO_WINDOW` 抑制该行为,与 piped stdio 兼容。
//!
//! macOS / Linux 无此概念,helper 是 no-op(调用点不用写 cfg 分叉)。

/// `CREATE_NO_WINDOW`(winbase.h)。仅 Windows 使用。
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 进程身份与 socket→PID 归属(生产 consumer 准入与资格验证共用;Task 3
/// 从 codex_qualification launch 测试模块提取,保持单一实现)。
pub mod identity;
pub(crate) mod verified_exec;

/// std::process::Command 变体。Windows 下设 CREATE_NO_WINDOW;其他平台 no-op。
pub fn no_window(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// tokio::process::Command 变体(agents install 等 async 路径)。
pub fn no_window_tokio(cmd: &mut tokio::process::Command) {
    #[cfg(windows)]
    {
        // tokio 1.52 起 `tokio::os` 模块私有化,CommandExt trait 路径
        // 不可用;`Command::creation_flags` 成为 inherent 方法
        // (cfg_windows 门控,见 tokio process/mod.rs),直接调用即可。
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// no-op 语义:配置后 Command 仍可正常 spawn 并拿到输出。
    /// (Windows 语义 —— 真的不弹窗 —— 由 CI windows-latest leg 与
    /// 手工验证覆盖;host 侧只锁「helper 不破坏既有行为」。)
    #[test]
    fn no_window_keeps_command_functional() {
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg("printf ok");
        no_window(&mut cmd);
        let out = cmd.output().expect("spawn sh");
        assert!(out.status.success());
        assert_eq!(out.stdout, b"ok");
    }

    #[test]
    fn no_window_tokio_keeps_command_functional() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.arg("-c").arg("printf ok");
            no_window_tokio(&mut cmd);
            let out = cmd.output().await.expect("spawn sh");
            assert!(out.status.success());
            assert_eq!(out.stdout, b"ok");
        });
    }
}
