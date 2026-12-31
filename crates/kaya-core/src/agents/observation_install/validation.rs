//! 官方配置校验：只有 Kimi 有已确认的只读入口 `doctor config`。
//! 使用后端已检测并 canonicalize 的同一 CLI 入口，绝不从 PATH 换程序；
//! 不读 stdout/stderr，失败与超时都只映射成固定短码。
use super::*;
use crate::agents::observation::identity::ExactVersionInvocation;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// 校验失败（启动失败、超时、非零退出）的唯一出口短码。
pub const VALIDATION_FAILED: &str = "observation_config_validation_failed";
/// 安装 Kimi 却没有精确校验入口时的短码；不得静默 Noop。
pub const VALIDATOR_UNAVAILABLE: &str = "observation_config_validator_unavailable";
/// 绝对上限：真实 Kimi `doctor config` 冷启动实测 ~0.77s，1s 余量过窄。
/// 1500ms 仍短于配置写入共用的 2s `config_lock` 等待上界（`lock_paths`），
/// 也在 Hook 自身的 1s 预算之外只多一次有界校验；超时仍按失败 fail-closed。
pub const VALIDATION_TIMEOUT: Duration = Duration::from_millis(1500);

/// 只有官方已确认只读校验入口的 Agent 才要求校验器；其余三家不臆造命令。
pub fn requires_official_validator(agent_id: &str) -> bool {
    agent_id == "kimi-code"
}

/// 可注入的配置校验器：测试注入假实现，生产只在 Kimi 注入官方实现。
pub trait ConfigValidator: Send + Sync {
    fn validate(&self, target: &ObservationTarget, timeout: Duration) -> Result<(), String>;
}

/// 官方 Kimi 校验器：固定 argv `doctor config`，`KIMI_CODE_HOME` 为目标配置目录。
pub struct OfficialConfigValidator {
    invocation: ExactVersionInvocation,
}
impl OfficialConfigValidator {
    pub fn new(invocation: ExactVersionInvocation) -> Self {
        Self { invocation }
    }
}
impl ConfigValidator for OfficialConfigValidator {
    fn validate(&self, target: &ObservationTarget, timeout: Duration) -> Result<(), String> {
        if !requires_official_validator(&target.agent_id) {
            return Ok(());
        }
        let home = target
            .config_path
            .parent()
            .ok_or_else(|| VALIDATION_FAILED.to_owned())?;
        let mut cmd = Command::new(&self.invocation.executable);
        if let Some(script) = &self.invocation.script {
            cmd.arg(script);
        }
        cmd.args(["doctor", "config"])
            // 只读校验：不注入任何凭据，输出全部丢弃。
            .env("KIMI_CODE_HOME", home)
            .env("PATH", crate::agents::detect::augmented_path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        crate::process::no_window(&mut cmd);
        let mut child = cmd.spawn().map_err(|_| VALIDATION_FAILED.to_owned())?;
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    return if status.success() {
                        Ok(())
                    } else {
                        Err(VALIDATION_FAILED.to_owned())
                    }
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                // 超时与读取错误都 kill 掉真正挂住的进程。
                Ok(None) | Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(VALIDATION_FAILED.to_owned());
                }
            }
        }
    }
}
