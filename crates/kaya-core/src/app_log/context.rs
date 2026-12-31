//! verify trace context provider(2026-11-10 桌面全链路验收,Task 2,设计 §6)。
//!
//! 把验收 run 的动作元数据(`run_id` / `scenario_id` / `revision` /
//! `action_seq`)关联进既有 `app_log` JSONL(`{ts,tag,level,payload}`,
//! 0o600),不新建正文日志或调试 IPC:
//!
//! - scope 由 src-tauri 的 isolated-test 门(`verify_scope` 特殊分支)登记,
//!   **只有合法 isolated run 才注册 provider**;feature-off / 普通 dev
//!   进程永远不注册,日志行形状与生产逐字一致;
//! - 写路径(`io::append_line_in_blocking`)在 provider 存在时把当前
//!   scope 以**服务端 stamp** 形式附加到 `payload.verify`,覆盖调用方
//!   同名字段(scope 不是任意 payload 注入通道);
//! - 异步 apply(`agent_runtime_config_apply*`)在**入口**取一次快照,
//!   结局事件用 [`stamp_with`] 固定该快照 —— 后续动作更新 scope 不会
//!   串改已在途事件的归属;无 provider 时 `action_seq = null` 语义由
//!   scope 的 `action_seq: Option<u64>` 表达(未登记即不附加)。

use serde_json::Value;
use std::sync::RwLock;

/// 当前动作区间的关联元数据。严格形状(见 [`VerifyContext::parse_scope`])。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyContext {
    /// 12 位小写十六进制,与 isolated manifest 的 `run_id` 逐字相等。
    pub run_id: String,
    /// `^[A-Za-z0-9_-]{1,64}$`(与 app_log tag 同字符集,不含路径分隔符)。
    pub scenario_id: String,
    /// 单调递增的 scenario revision;旧 revision 的 scope 更新被拒绝。
    pub revision: u64,
    /// 当前动作序号;动作区间之外 / 无法归属时为 `None`(写 `null`)。
    pub action_seq: Option<u64>,
}

const RUN_ID_LEN: usize = 12;

fn is_valid_run_id(run_id: &str) -> bool {
    run_id.len() == RUN_ID_LEN
        && run_id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_valid_scenario_id(scenario_id: &str) -> bool {
    !scenario_id.is_empty()
        && scenario_id.len() <= 64
        && scenario_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

impl VerifyContext {
    /// 严格解析 `verify_scope` payload:必须是以 `run_id` / `scenario_id` /
    /// `revision` / `action_seq` **恰好四键**组成的 JSON object。
    ///
    /// 多余字段(包括嵌套 secret 形态的键)一律拒绝 —— scope 不是任意
    /// payload 注入通道;`revision` / `action_seq` 必须是 JSON u64 或
    /// `null`,拒绝负值、浮点与字符串形态。
    pub fn parse_scope(payload: &Value) -> Result<Self, String> {
        const KEYS: [&str; 4] = ["run_id", "scenario_id", "revision", "action_seq"];
        let obj = payload
            .as_object()
            .ok_or_else(|| "verify scope must be a JSON object".to_string())?;
        for key in obj.keys() {
            if !KEYS.contains(&key.as_str()) {
                return Err(format!("verify scope has unexpected field {key:?}"));
            }
        }
        let run_id = obj
            .get("run_id")
            .and_then(Value::as_str)
            .filter(|value| is_valid_run_id(value))
            .ok_or_else(|| "run_id must be a 12-char lowercase hex string".to_string())?
            .to_string();
        let scenario_id = obj
            .get("scenario_id")
            .and_then(Value::as_str)
            .filter(|value| is_valid_scenario_id(value))
            .ok_or_else(|| "scenario_id must match ^[A-Za-z0-9_-]{1,64}$".to_string())?
            .to_string();
        let revision = obj
            .get("revision")
            .and_then(Value::as_u64)
            .ok_or_else(|| "revision must be a JSON u64".to_string())?;
        let action_seq = match obj.get("action_seq") {
            Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .ok_or_else(|| "action_seq must be a JSON u64 or null".to_string())?,
            ),
            None => return Err("action_seq is required (u64 or null)".to_string()),
        };
        Ok(Self {
            run_id,
            scenario_id,
            revision,
            action_seq,
        })
    }

    /// 附加到 app_log payload 的 `verify` 块(恰好四键,形状固定)。
    pub fn to_payload(&self) -> Value {
        serde_json::json!({
            "run_id": self.run_id,
            "scenario_id": self.scenario_id,
            "revision": self.revision,
            "action_seq": self.action_seq,
        })
    }
}

/// 进程内 provider。isolated-test 门登记前恒为 `None` —— 普通生产 /
/// feature-off 进程从未注册,写路径的 stamp 是 no-op,行形状不变。
static SCOPE: RwLock<Option<VerifyContext>> = RwLock::new(None);

/// 当前 scope 的快照(值拷贝)。异步 apply 在**入口**取一次并固定,
/// 后续 scope 更新不影响已取快照。
pub fn current_scope() -> Option<VerifyContext> {
    SCOPE.read().ok().and_then(|guard| guard.clone())
}

/// 登记(或更新)当前动作区间。同一进程内 `run_id` 不可变;
/// `revision` 不可回退(`<` 拒绝,等值允许 —— 同一动作重复登记)。
pub fn set_scope(next: VerifyContext) -> Result<(), String> {
    let mut guard = SCOPE
        .write()
        .map_err(|_| "verify scope lock poisoned".to_string())?;
    if let Some(prev) = guard.as_ref() {
        if prev.run_id != next.run_id {
            return Err("verify scope run_id is immutable within a process".to_string());
        }
        if next.revision < prev.revision {
            return Err(format!(
                "verify scope revision must not go backwards ({} < {})",
                next.revision, prev.revision
            ));
        }
    }
    *guard = Some(next);
    Ok(())
}

pub fn clear_scope() {
    replace_scope(None);
}

fn replace_scope(next: Option<VerifyContext>) {
    if let Ok(mut guard) = SCOPE.write() {
        *guard = next;
    }
}

/// 写路径自动附加:provider 存在时把**当前** scope 盖到 `payload.verify`。
pub fn stamp(payload: &mut Value) {
    if let Some(scope) = current_scope() {
        stamp_with(payload, &scope);
    }
}

/// 用**显式快照**附加(异步 apply 入口 context),不读当前 provider —
/// 后续动作更新 scope 不会串改本次 apply 的事件归属。
pub fn stamp_with(payload: &mut Value, scope: &VerifyContext) {
    payload["verify"] = scope.to_payload();
}

/// 测试/受控入口的 scope guard:登记指定 context,drop 时恢复原状态。
///
/// 注意是**进程级全局态** —— 并行测试必须自行串行化(见 tests 的锁)。
pub struct VerifyScopeGuard {
    previous: Option<VerifyContext>,
}

impl VerifyScopeGuard {
    pub fn new(ctx: VerifyContext) -> Self {
        let previous = current_scope();
        replace_scope(Some(ctx));
        Self { previous }
    }
}

impl Drop for VerifyScopeGuard {
    fn drop(&mut self) {
        replace_scope(self.previous.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// context 是进程级全局态,同模块测试互斥(不跨模块抢其它锁)。
    /// 容忍中毒:一个用例 panic 不拖垮同进程其余用例(此处互斥仅为
    /// 隔离全局态,持锁期间不维护需一致性回滚的不变量)。
    static CONTEXT_LOCK: Mutex<()> = Mutex::new(());

    fn context_lock() -> std::sync::MutexGuard<'static, ()> {
        CONTEXT_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn valid_context_with_seq(action_seq: Option<u64>) -> VerifyContext {
        VerifyContext {
            run_id: "abc123def456".to_string(),
            scenario_id: "boot".to_string(),
            revision: 3,
            action_seq,
        }
    }

    fn valid_scope_payload(action_seq: Option<u64>) -> Value {
        valid_context_with_seq(action_seq).to_payload()
    }

    async fn read_last_line(dir: &std::path::Path) -> Value {
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let content =
            std::fs::read_to_string(dir.join(format!("app-{today}.jsonl"))).expect("read jsonl");
        let line = content.lines().last().expect("at least one line");
        serde_json::from_str(line).expect("parse jsonl line")
    }

    /// brief Step 1 基准:guard 存活期间写行带 `payload.verify`,drop 后
    /// 恢复旧形状(逐字四键,无 verify)。
    #[tokio::test]
    async fn guard_attaches_verify_only_while_alive() {
        let _lock = context_lock();
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path();

        let guard = VerifyScopeGuard::new(valid_context_with_seq(Some(17)));
        crate::app_log::io::append_line_in(
            dir,
            "agent_runtime",
            "info",
            serde_json::json!({"event": "runtime_open_sequence"}),
        )
        .await
        .expect("append");
        let stamped = read_last_line(dir).await;
        assert_eq!(stamped["payload"]["verify"]["action_seq"], 17);
        assert_eq!(stamped["payload"]["verify"]["run_id"], "abc123def456");
        assert_eq!(stamped["payload"]["verify"]["scenario_id"], "boot");
        assert_eq!(stamped["payload"]["verify"]["revision"], 3);
        assert_eq!(stamped["payload"]["event"], "runtime_open_sequence");
        drop(guard);

        crate::app_log::io::append_line_in(
            dir,
            "agent_runtime",
            "info",
            serde_json::json!({"event": "runtime_open_sequence"}),
        )
        .await
        .expect("append");
        let plain = read_last_line(dir).await;
        assert!(
            plain["payload"].get("verify").is_none(),
            "feature-off/no-provider line must have no verify: {plain}"
        );
    }

    /// feature-off(无 provider)行结构逐字保持 `{ts,tag,level,payload}`,
    /// payload 与调用方输入完全一致(连键序观察都通过 serde 值比较)。
    #[tokio::test]
    async fn no_provider_line_shape_is_unchanged() {
        let _lock = context_lock();
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path();
        assert!(
            current_scope().is_none(),
            "no provider in unit test process"
        );

        crate::app_log::io::append_line_in(
            dir,
            "cursor",
            "info",
            serde_json::json!({"stage": "A"}),
        )
        .await
        .expect("append");
        let line = read_last_line(dir).await;
        let mut keys: Vec<&str> = line
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["level", "payload", "tag", "ts"]);
        assert_eq!(line["payload"], serde_json::json!({"stage": "A"}));
    }

    #[test]
    fn parse_scope_accepts_valid_shapes() {
        let ctx = VerifyContext::parse_scope(&valid_scope_payload(Some(17))).expect("parse");
        assert_eq!(ctx, valid_context_with_seq(Some(17)));
        // action_seq 显式 null = 动作区间外 / 无法归属。
        let ctx = VerifyContext::parse_scope(&valid_scope_payload(None)).expect("parse null seq");
        assert_eq!(ctx.action_seq, None);
        // revision 0 合法(首个 revision)。
        let mut payload = valid_scope_payload(Some(0));
        payload["revision"] = 0.into();
        assert!(VerifyContext::parse_scope(&payload).is_ok());
        // 大 u64 边界(不走 JS Number 往返)。
        let mut payload = valid_scope_payload(Some(u64::MAX));
        payload["revision"] = u64::MAX.into();
        assert_eq!(
            VerifyContext::parse_scope(&payload).unwrap().action_seq,
            Some(u64::MAX)
        );
    }

    #[test]
    fn parse_scope_rejects_missing_fields() {
        for key in ["run_id", "scenario_id", "revision", "action_seq"] {
            let mut payload = valid_scope_payload(Some(1));
            payload.as_object_mut().unwrap().remove(key);
            assert!(
                VerifyContext::parse_scope(&payload).is_err(),
                "missing {key} must be rejected: {payload}"
            );
        }
    }

    #[test]
    fn parse_scope_rejects_bad_shapes() {
        let cases: Vec<Value> = vec![
            // 非 object
            serde_json::json!("abc123def456"),
            serde_json::json!([1, 2, 3]),
            // 多余字段(含嵌套 secret 形态键)—— scope 不是注入通道。
            serde_json::json!({ "run_id": "abc123def456", "scenario_id": "boot", "revision": 1, "action_seq": 1, "api_key": "x" }),
            serde_json::json!({ "run_id": "abc123def456", "scenario_id": "boot", "revision": 1, "action_seq": 1, "nested": {"token": "x"} }),
            // run_id 形状。
            serde_json::json!({ "run_id": "abc123def45", "scenario_id": "boot", "revision": 1, "action_seq": 1 }),
            serde_json::json!({ "run_id": "abc123def4567", "scenario_id": "boot", "revision": 1, "action_seq": 1 }),
            serde_json::json!({ "run_id": "ABC123DEF456", "scenario_id": "boot", "revision": 1, "action_seq": 1 }),
            serde_json::json!({ "run_id": "abc123def45g", "scenario_id": "boot", "revision": 1, "action_seq": 1 }),
            serde_json::json!({ "run_id": 42, "scenario_id": "boot", "revision": 1, "action_seq": 1 }),
            // scenario_id 形状。
            serde_json::json!({ "run_id": "abc123def456", "scenario_id": "", "revision": 1, "action_seq": 1 }),
            serde_json::json!({ "run_id": "abc123def456", "scenario_id": "a/b", "revision": 1, "action_seq": 1 }),
            serde_json::json!({ "run_id": "abc123def456", "scenario_id": "a b", "revision": 1, "action_seq": 1 }),
            serde_json::json!({ "run_id": "abc123def456", "scenario_id": "路径", "revision": 1, "action_seq": 1 }),
            // revision:字符串 / 负值 / 浮点。
            serde_json::json!({ "run_id": "abc123def456", "scenario_id": "boot", "revision": "3", "action_seq": 1 }),
            serde_json::json!({ "run_id": "abc123def456", "scenario_id": "boot", "revision": -1, "action_seq": 1 }),
            serde_json::json!({ "run_id": "abc123def456", "scenario_id": "boot", "revision": 1.5, "action_seq": 1 }),
            serde_json::json!({ "run_id": "abc123def456", "scenario_id": "boot", "action_seq": 1 }),
            // action_seq:字符串 / 负值 / 缺键。
            serde_json::json!({ "run_id": "abc123def456", "scenario_id": "boot", "revision": 1, "action_seq": "17" }),
            serde_json::json!({ "run_id": "abc123def456", "scenario_id": "boot", "revision": 1, "action_seq": -1 }),
            serde_json::json!({ "run_id": "abc123def456", "scenario_id": "boot", "revision": 1 }),
        ];
        for (i, payload) in cases.iter().enumerate() {
            assert!(
                VerifyContext::parse_scope(payload).is_err(),
                "case {i} must be rejected: {payload}"
            );
        }
    }

    #[test]
    fn set_scope_rejects_revision_regression_and_run_id_change() {
        let _lock = context_lock();
        let _guard = VerifyScopeGuard::new(valid_context_with_seq(Some(1)));

        let mut older = valid_context_with_seq(Some(2));
        older.revision = 2;
        assert!(set_scope(older).is_err(), "revision regression rejected");
        // 等值 revision 允许(同一动作重复登记)。
        let same = valid_context_with_seq(Some(9));
        assert!(set_scope(same).is_ok(), "equal revision re-register ok");
        // run_id 不可变。
        let mut other_run = valid_context_with_seq(Some(3));
        other_run.run_id = "fff999eee888".to_string();
        assert!(set_scope(other_run).is_err(), "run_id change rejected");
        assert_eq!(
            current_scope().unwrap().run_id,
            "abc123def456",
            "rejected updates must not mutate state"
        );
    }

    /// 异步 apply 语义:stamp_with 固定入口快照,当前 scope 随后变化
    /// 不影响已盖快照(后续动作不能串改它)。
    #[test]
    fn stamp_with_pins_entry_snapshot_against_later_scope_updates() {
        let _lock = context_lock();
        let entry = valid_context_with_seq(Some(5));
        let guard = VerifyScopeGuard::new(entry.clone());

        let mut payload = serde_json::json!({"event": "runtime_apply_begin"});
        stamp_with(&mut payload, &entry);
        // 后续动作(scope 已更新到 seq 6)—— 已 stamp 的 payload 不变。
        set_scope(valid_context_with_seq(Some(6))).expect("advance scope");
        assert_eq!(payload["verify"]["action_seq"], 5);
        assert_eq!(payload["verify"]["run_id"], entry.run_id);
        drop(guard);
    }

    /// scope 激活时调用方 payload 自带的 `verify` 键被服务端 stamp 覆盖
    /// —— 不开放任意 payload 注入关联。
    #[tokio::test]
    async fn caller_verify_key_is_overwritten_by_server_stamp() {
        let _lock = context_lock();
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path();
        let guard = VerifyScopeGuard::new(valid_context_with_seq(Some(8)));

        crate::app_log::io::append_line_in(
            dir,
            "cursor",
            "info",
            serde_json::json!({"stage": "A", "verify": {"forged": true}}),
        )
        .await
        .expect("append");
        let line = read_last_line(dir).await;
        assert_eq!(
            line["payload"]["verify"],
            valid_context_with_seq(Some(8)).to_payload()
        );
        drop(guard);
    }
}
