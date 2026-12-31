//! verify trace scope(2026-11-10 桌面全链路验收,Task 2,设计 §6)。
//!
//! 把真实 UI 动作与既有 Rust `app_log` 关联:`run_id` / `scenario_id` /
//! `revision` / `action_seq` 经 **app_log_append 的 `tag = "verify_scope"`
//! 特殊分支**登记为进程内 context provider(实现在 kaya-core
//! `app_log::context`),后续每条 app_log 事件自动带上 `payload.verify`。
//!
//! 硬边界:
//! - **不新增 IPC 命令或 capability** —— scope 只复用既有 `app_log_append`;
//! - **只有合法 isolated run 才启用**:isolated-test feature 编译、且
//!   isolated_test 完整身份闸(profile / manifest / HOME 一致)通过;
//!   feature-off / 身份非法时拒绝登记,行为与生产一致;
//! - scope 的 `run_id` 必须与 manifest run id 逐字相等;
//! - scope 是「当前动作区间」的关联,不是分布式因果追踪;异步 apply 在
//!   入口取快照(见 `agent_runtime_config_tauri`),后续动作不串改。

use kaya_core::app_log::context::VerifyContext;

/// `app_log_append` 的 scope 特殊分支 tag。拦截后**不写成普通日志行**
/// (scope 不是任意 payload 注入通道)。
pub(crate) const SCOPE_TAG: &str = "verify_scope";

/// 登记当前动作区间。只有合法 isolated-test run 才接受;
/// 其余情形(含 feature-off)一律 Err,零全局状态变更。
pub(crate) fn apply_scope(payload: &serde_json::Value) -> Result<(), String> {
    if !cfg!(feature = "isolated-test") {
        return Err("verify_scope rejected: isolated-test feature disabled".to_string());
    }
    // 完整 isolated 身份闸(profile / manifest / HOME 一致,Task 1/5 语义):
    // 身份非法的进程绝不注册 scope —— 与 secret 后端选择同一道闸。
    let gate = crate::isolated_test::current_gate();
    if !crate::isolated_test::in_memory_backend_allowed(&gate) {
        return Err("verify_scope rejected: invalid isolated run identity".to_string());
    }
    let ctx =
        VerifyContext::parse_scope(payload).map_err(|e| format!("verify_scope rejected: {e}"))?;
    // run 身份绑定:scope 的 run_id 必须与 manifest run id 逐字相等,
    // 不接收其他 run 的 scope(防止跨 run 串关联)。
    let Some(manifest_run) = crate::isolated_test::manifest_run_id() else {
        return Err("verify_scope rejected: manifest missing".to_string());
    };
    if ctx.run_id != manifest_run {
        return Err("verify_scope rejected: run_id mismatch".to_string());
    }
    kaya_core::app_log::context::set_scope(ctx).map_err(|e| format!("verify_scope rejected: {e}"))
}

/// 异步 apply 的入口快照:本次执行的所有事件(begin / 逐字段结局)
/// 固定用这一个 context,后续 scope 更新不影响。
pub(crate) fn entry_context() -> Option<VerifyContext> {
    kaya_core::app_log::context::current_scope()
}

/// `runtime_open_sequence` 的 app_log 形态(零正文,无 pane 内容)。
/// 此前是 `[kaya-verify]` stderr 单行(uncommitted Kimi hunk),Task 2 起
/// 迁移到既有 app_log,由 context provider 自动关联当前 action_seq。
///
/// **口径(Task 6H)**:这是「本次字段的**原生交互序列**已发出」的标记 ——
/// Kimi / Claude / OpenCode 的模型与思考字段走「开 picker → 定位行 →
/// 提交 → 重开核验」,标记落在 picker 打开那一刻;Codex 的模型字段走
/// **当前会话直参**(`/model <别名>`)—— 生产路径**不开 picker**,但它同样
/// 是真实的原生交互序列,必须留下同样的标记,否则桌面验收无法用同一套
/// 证据口径区分「原生序列真的发生过」与「凭空报 applied」。
pub(crate) fn log_open_sequence() {
    #[cfg(test)]
    OPEN_SEQUENCE_CALLS.with(|calls| calls.set(calls.get() + 1));
    #[cfg(feature = "isolated-test")]
    kaya_core::app_log::io::append_line_blocking(
        "agent_runtime",
        "info",
        serde_json::json!({"event": "runtime_open_sequence"}),
    );
}

/// 测试专用计数:本进程内已发出的原生交互序列标记数(线程局部,各测试线程
/// 互不干扰)。只用于回归断言「某个字段路径**确实**发过标记」。
#[cfg(test)]
thread_local! {
    pub(crate) static OPEN_SEQUENCE_CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// 测试专用读取口:当前线程已发出的原生交互序列标记数。
#[cfg(test)]
pub(crate) fn open_sequence_calls() -> u32 {
    OPEN_SEQUENCE_CALLS.with(|calls| calls.get())
}

/// `runtime_native_probe` 的 app_log 形态(零正文,无 pane 内容)。
///
/// **口径(Task 6I / 6J)**:只读原生探测(codex 发一次 `/status` 读当前
/// 思考档位 / 权限 preset;claude-code 重开 `/model` picker 读 ✔ 行的
/// 当前模型别名)也是真实的原生交互序列,但它**不是字段 apply** —— 用独立
/// 事件名与 `runtime_open_sequence` 区分,避免把「探测交互」与「字段写入
/// 交互」拼成同一份证据。`field` 只接受调用方传入的闭集常量
/// (`"thinking"` / `"permission"` / `"model"`),不带任何值或正文。
pub(crate) fn log_native_probe(field: &'static str) {
    #[cfg(test)]
    NATIVE_PROBE_CALLS.with(|calls| calls.set(calls.get() + 1));
    #[cfg(feature = "isolated-test")]
    kaya_core::app_log::io::append_line_blocking(
        "agent_runtime",
        "info",
        serde_json::json!({"event": "runtime_native_probe", "field": field}),
    );
    #[cfg(not(feature = "isolated-test"))]
    let _ = field;
}

// 测试专用计数:本进程内已发出的只读原生探测标记数(线程局部)。
#[cfg(test)]
thread_local! {
    pub(crate) static NATIVE_PROBE_CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// 测试专用读取口:当前线程已发出的只读原生探测标记数。
#[cfg(test)]
pub(crate) fn native_probe_calls() -> u32 {
    NATIVE_PROBE_CALLS.with(|calls| calls.get())
}

/// 写入闸拒绝原因的**零正文**诊断:只有固定短码,没有终端正文、样式正文、
/// 键值或任何自由文本(原因集合是闭集,调用点只传短码常量)。
///
/// 用途:键被逐键写入闸拒掉时,现场需要知道**是哪一项原帧比较**失败
/// (屏文 / 网格 / resize / 指纹 / 样式帧 / 回执),而不是只看到一个
/// `agent_runtime_verify_failed`。
pub(crate) fn log_write_gate(reason: &'static str) {
    #[cfg(test)]
    WRITE_GATE_CALLS.with(|calls| calls.set(calls.get() + 1));
    // feature-off 时没有 app_log 出口:显式消费参数,不留 unused 警告。
    let _ = reason;
    #[cfg(feature = "isolated-test")]
    kaya_core::app_log::io::append_line_blocking(
        "agent_runtime",
        "info",
        serde_json::json!({"event": "runtime_write_gate", "reason": reason}),
    );
}

#[cfg(test)]
thread_local! {
    static WRITE_GATE_CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn write_gate_calls() -> u32 {
    WRITE_GATE_CALLS.with(|calls| calls.get())
}

/// 驱动层(逐键执行 / 读屏 / 区域发现)的**零正文**诊断短码。
///
/// 与 [`log_write_gate`] 同一口径:只有固定短码,没有终端正文、样式正文、
/// 键值或自由文本。写入闸之外的失败(读屏单步超时、区域没找到、目标行
/// 不唯一、picker 没闭合 …)也要能被现场一眼定位。
pub(crate) fn log_driver_gate(reason: &'static str) {
    // feature-off 时没有 app_log 出口:显式消费参数,不留 unused 警告。
    #[cfg(test)]
    DRIVER_GATE_CALLS.with(|calls| calls.borrow_mut().push(reason));
    let _ = reason;
    #[cfg(feature = "isolated-test")]
    kaya_core::app_log::io::append_line_blocking(
        "agent_runtime",
        "info",
        serde_json::json!({"event": "runtime_driver_gate", "reason": reason}),
    );
}

/// 测试专用:本线程已发出的驱动层短码(线程局部,各测试线程互不干扰)。
/// 只用于断言「某个失败路径**确实**打出了这组固定 token」,不改变生产行为。
#[cfg(test)]
thread_local! {
    pub(crate) static DRIVER_GATE_CALLS: std::cell::RefCell<Vec<&'static str>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub(crate) fn driver_gate_calls() -> Vec<&'static str> {
    DRIVER_GATE_CALLS.with(|calls| calls.borrow().clone())
}

#[cfg(test)]
pub(crate) fn clear_driver_gate_calls() {
    DRIVER_GATE_CALLS.with(|calls| calls.borrow_mut().clear());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// feature-off(本命令的默认 feature 形态)下 scope 登记必须拒绝,
    /// 且不触碰全局 provider 状态。
    #[test]
    fn rejects_scope_registration_when_feature_disabled() {
        let payload = serde_json::json!({
            "run_id": "abc123def456",
            "scenario_id": "boot",
            "revision": 1,
            "action_seq": 1,
        });
        let err = apply_scope(&payload).expect_err("feature-off must reject scope");
        assert!(
            err.contains("verify_scope rejected"),
            "error must name the verify_scope gate: {err}"
        );
        assert!(
            kaya_core::app_log::context::current_scope().is_none(),
            "rejected registration must not mutate provider state"
        );
    }

    /// 入口快照语义:provider 未登记时入口 context 为 None —— 结局事件
    /// 不附加 verify(等价 action_seq = null 的「无法归属」语义)。
    #[test]
    fn entry_context_is_none_without_provider() {
        assert!(entry_context().is_none());
    }
}

/// feature 开启时的完整登记路径(身份闸 + manifest 绑定 + 单调 revision)。
#[cfg(all(test, feature = "isolated-test"))]
mod registration_tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Mutex;

    /// env 是进程级全局态:与 HOME 变更一样串行化(并叠加 HOME_LOCK)。
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    const RUN_ID: &str = "abc123def456";

    struct RunEnv {
        previous_home: Option<String>,
        previous_userprofile: Option<String>,
        previous_profile: Option<String>,
        _tmp: tempfile::TempDir,
    }

    /// 搭一个完整合法的 isolated run 身份:临时 HOME + manifest +
    /// profile namespace,全部指向同一 run id。
    fn setup_run() -> RunEnv {
        let tmp = tempfile::Builder::new()
            .prefix("kaya-verify-trace-test-")
            .tempdir()
            .expect("tempdir");
        let home = tmp.path().to_path_buf();
        let previous_home = std::env::var("HOME").ok();
        std::env::set_var("HOME", &home);
        let previous_userprofile = std::env::var("USERPROFILE").ok();
        std::env::set_var("USERPROFILE", &home);
        std::env::set_var("KAYA_DEV_PROFILE_ID", RUN_ID);
        crate::secret_tauri::configure_dev_profile_for_identifier("com.kaya.dev.abc123def456");
        let manifest = home.join("manifest.json");
        std::fs::write(
            &manifest,
            serde_json::json!({
                "format_version": 1,
                "mode": "run",
                "run_id": RUN_ID,
                "dirs": {"home": home.to_string_lossy()},
            })
            .to_string(),
        )
        .expect("write manifest");
        std::env::set_var("KAYA_VERIFY_MANIFEST", &manifest);
        RunEnv {
            previous_home,
            previous_userprofile,
            previous_profile: None,
            _tmp: tmp,
        }
    }

    impl Drop for RunEnv {
        fn drop(&mut self) {
            std::env::remove_var("KAYA_VERIFY_MANIFEST");
            std::env::remove_var("KAYA_DEV_PROFILE_ID");
            match &self.previous_home {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            match &self.previous_userprofile {
                Some(v) => std::env::set_var("USERPROFILE", v),
                None => std::env::remove_var("USERPROFILE"),
            }
            // profile namespace 复位到非 worktree 形态。
            crate::secret_tauri::configure_dev_profile_for_identifier("com.kaya");
            kaya_core::app_log::context::clear_scope();
        }
    }

    fn scope_payload(run_id: &str, revision: u64, action_seq: Option<u64>) -> serde_json::Value {
        serde_json::json!({
            "run_id": run_id,
            "scenario_id": "boot",
            "revision": revision,
            "action_seq": action_seq,
        })
    }

    #[test]
    fn registers_scope_for_valid_run_identity_and_stamps_app_log() {
        let _home_lock = crate::HOME_LOCK.lock();
        let _env_lock = ENV_LOCK.lock();
        let env = setup_run();

        apply_scope(&scope_payload(RUN_ID, 1, Some(17))).expect("valid scope registers");

        let ctx = entry_context().expect("provider active");
        assert_eq!(ctx.run_id, RUN_ID);
        assert_eq!(ctx.action_seq, Some(17));

        // 经既有 app_log_append 入口登记:返回固定标记,且不写普通日志行。
        let path = crate::app_log_tauri::app_log_append(crate::app_log_tauri::AppLogAppendArgs {
            tag: SCOPE_TAG.to_string(),
            level: "info".to_string(),
            payload: scope_payload(RUN_ID, 2, Some(18)),
        });
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let returned = rt.block_on(path).expect("scope append accepted");
        assert_eq!(returned, "verify_scope_registered");
        assert_eq!(entry_context().unwrap().action_seq, Some(18));
        drop(env);
    }

    #[test]
    fn rejects_scope_run_id_mismatching_manifest() {
        let _home_lock = crate::HOME_LOCK.lock();
        let _env_lock = ENV_LOCK.lock();
        let env = setup_run();
        let err = apply_scope(&scope_payload("fff999eee888", 1, Some(1)))
            .expect_err("run_id must match manifest");
        assert!(err.contains("run_id"), "got: {err}");
        drop(env);
    }

    #[test]
    fn rejects_scope_revision_going_backwards() {
        let _home_lock = crate::HOME_LOCK.lock();
        let _env_lock = ENV_LOCK.lock();
        let env = setup_run();
        apply_scope(&scope_payload(RUN_ID, 3, Some(1))).expect("first registration");
        let err = apply_scope(&scope_payload(RUN_ID, 2, Some(2)))
            .expect_err("revision regression rejected");
        assert!(err.contains("revision"), "got: {err}");
        assert_eq!(entry_context().unwrap().revision, 3);
        drop(env);
    }

    #[test]
    fn rejects_scope_when_manifest_identity_invalid() {
        let _home_lock = crate::HOME_LOCK.lock();
        let _env_lock = ENV_LOCK.lock();
        let env = setup_run();
        // 破坏身份:HOME 与 manifest 不符。
        std::env::set_var("HOME", PathBuf::from("/other/home"));
        let err =
            apply_scope(&scope_payload(RUN_ID, 1, Some(1))).expect_err("invalid identity rejected");
        assert!(
            err.contains("identity") || err.contains("run identity"),
            "got: {err}"
        );
        drop(env);
    }
}
