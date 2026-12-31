//! kaya-cli 的 agent 工具装配测试 —— 锁定 `llm_setup::build_state`
//! 构建的 ToolRegistry 里 agent 工具(agent_config / agent_manage)
//! 的注册契约,以及 agent_config 的 headless 标志确实生效。
//!
//! 为什么需要这层测试
//! ------------------
//! kaya-cli 与桌面 app 共用 kaya-core 的 agent loop 与 ToolRegistry。
//! core 层已有「headless 模式 agent_config edit 自动拒绝、不发授权
//! 事件、不写盘」的单元测试(kaya-core `agent_config.rs::tests::
//! headless_edit_auto_denied_without_event_or_write`),但那是直接
//! 构造工具的单元测试 —— 「CLI 的 registry 里注册了哪些工具」
//! 「build_state 装配出来的 agent_config 是否真的 headless」此前没
//! 有装配层覆盖。chat_driver.rs 第 7 步的注释记录过同类事故:每回合
//! 重建 registry 时漏注册 agent_config,模型看到广告却执行不了
//! (ToolError::NotFound,R3-CLI-M1)。本文件是防这类装配漂移的
//! tripwire。
//!
//! 与桌面注册集的对比(2026-09-09 现状):
//! - 桌面注册点:src-tauri/src/lib.rs::setup(probe_env / run_shell /
//!   list_dir)+ src-tauri/src/llm_commands.rs `llm_chat` 每回合重建
//!   (terminal_read / terminal_write[coding 总闸] / task_list /
//!   schedule_manage / agent_config / agent_manage / tavily*)。
//! - CLI 注册点:crates/kaya-cli/src/llm_setup.rs::build_state
//!   (probe_env / run_shell / list_dir / agent_config[headless])。
//! - **agent_manage 不在 CLI 注册是刻意设计,不是缺口**:CLI 没有
//!   安装引擎(AgentActionStarter 抽象要桌面端 AppHandle,见
//!   kaya-core/src/llm/tools/agent_manage.rs 模块头与
//!   llm_commands.rs 注册处注释「headless CLI 不注册本工具」)。
//!   下面锁的是「不注册」这一现状;将来 CLI 若引入安装引擎,这里会
//!   红,提醒同步评估 system prompt 条件行与隐私论证。

use std::sync::Arc;

use kaya_cli::config::{Config, LlmConfig, RunShellConfig};
use kaya_core::llm::agent_events::RecordingSink;
use kaya_core::llm::config_edit_grants;
use kaya_core::llm::scrub::ScrubLevel;
// 具体类型 AgentConfigTool 上调 execute 需要 Tool trait 在作用域内
// (registry.get 返回的 Arc<dyn Tool> 不需要)。
use kaya_core::llm::tool_registry::Tool;
use kaya_core::llm::tools::agent_config::AgentConfigTool;

/// 与 `llm_setup.rs` 内联测试同款的 Config:build_state 对 remote /
/// 未配置 base_url 一律要求 api_key,显式给一个,避免 api_key 校验
/// 先于被测分支失败。
fn temp_config(tmp: &std::path::Path) -> Config {
    Config {
        path: tmp.join("config.toml"),
        llm: LlmConfig {
            api_key: Some("sk-test".into()),
            ..LlmConfig::default()
        },
        run_shell: RunShellConfig::default(),
    }
}

/// 把 HOME / USERPROFILE / KIMI_CODE_HOME / CODEX_HOME 全部钉进
/// tempdir,返回快照供 `restore_env` 还原。调用前必须先持
/// `kaya_cli::ENV_LOCK`(跨测试模块的 env 串行化约定,见 lib.rs)。
/// 后两个覆盖变量若被开发机真实设置,`agent_home` 会解析到 tempdir
/// 之外,让「不落盘」断言指错地方,所以一并钉死。
fn pin_env(tmp: &std::path::Path) -> Vec<(&'static str, Option<std::ffi::OsString>)> {
    let vars = ["HOME", "USERPROFILE", "KIMI_CODE_HOME", "CODEX_HOME"];
    let saved: Vec<_> = vars.iter().map(|v| (*v, std::env::var_os(v))).collect();
    unsafe {
        std::env::set_var("HOME", tmp);
        std::env::set_var("USERPROFILE", tmp);
        // kimi-code 的 home 语义是配置目录本体(官方:配置文件是
        // $KIMI_CODE_HOME/config.toml);codex 的 home 语义是配置目录
        // 本身(配置在 $CODEX_HOME/kaya.config.toml)。
        std::env::set_var("KIMI_CODE_HOME", tmp.join(".kimi-code"));
        std::env::set_var("CODEX_HOME", tmp.join(".codex"));
    }
    saved
}

/// 先还原 env、再释放锁、最后才断言(同 llm_setup 内联测试模式)——
/// 断言失败 unwind 时 env 已还原,不会级联污染其它 HOME 依赖的测试。
fn restore_env(saved: Vec<(&'static str, Option<std::ffi::OsString>)>) {
    for (name, value) in saved {
        match value {
            Some(v) => unsafe { std::env::set_var(name, v) },
            None => unsafe { std::env::remove_var(name) },
        }
    }
}

/// 本地等价物:kaya-core 的 `dummy_abort_rx` 是 cfg(test) 门内物品,
/// 跨 crate 不可见(与 llm_setup 内联测试同款)。
fn never_abort_rx() -> tokio::sync::watch::Receiver<bool> {
    tokio::sync::watch::channel(false).1
}

/// ENV_LOCK 必须横跨依赖 env 的 await(build_state / tool.execute),
/// 与 llm_setup 内联测试同款「持锁跨 await」模式。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn cli_registry_locks_exact_tool_set_vs_desktop() {
    let _guard = kaya_cli::ENV_LOCK.lock();
    let tmp = tempfile::tempdir().unwrap();
    let saved = pin_env(tmp.path());

    let result = kaya_cli::llm_setup::build_state(&temp_config(tmp.path())).await;

    restore_env(saved);
    drop(_guard);

    let state = result.expect("build_state must succeed with HOME pinned");
    let defs = state
        .tools
        .lock()
        .await
        .definitions(kaya_core::llm::locale::Locale::ZhCn);
    let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();

    // 锁住 CLI 可见工具集，避免桌面功能意外开放给 headless 调用。
    assert_eq!(
        names,
        ["agent_config", "list_dir", "probe_env", "run_shell"],
        "CLI 只应注册基本工具和 agent_config"
    );

    // 仅桌面的工具逐个点名断言缺席,作为「与桌面注册集对比」的显式
    // 文档(精确集合断言已隐含,这里给未来的回归一个可读的失败信息)。
    for desktop_only in [
        "terminal_read",   // CLI 无 tab(llm_setup.rs LLMState::new 注释)
        "terminal_write",  // coding 模式受控写入,仅桌面 per-turn 注册
        "task_list",       // 任务清单快照由桌面前端每回合透传
        "schedule_manage", // 定时任务管理,桌面 store 驱动
        "tavily_search",   // CLI 不支持 Tavily 搜索(llm_setup.rs 注释)
        "tavily_extract",
        "agent_manage", // 刻意不注册:CLI 无安装引擎(见文件头注释)
    ] {
        assert!(
            !names.contains(&desktop_only),
            "{desktop_only} 是仅桌面工具,不应出现在 CLI registry: {names:?}"
        );
    }
}

/// headless 标志的可观测契约:经 build_state 真实装配出来的
/// agent_config,对全部 4 个受支持 agent 的 edit 一律自动拒绝
/// (host marker + 引导手动编辑),且不落地任何字节。若 build_state
/// 哪天把 headless 置成 false,这里立刻红:输出会变成「授权卡片」
/// 措辞、metadata 会变成 grantRequested。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn cli_agent_config_edit_auto_denied_for_all_supported_agents() {
    let _guard = kaya_cli::ENV_LOCK.lock();
    let tmp = tempfile::tempdir().unwrap();
    let saved = pin_env(tmp.path());

    let result = kaya_cli::llm_setup::build_state(&temp_config(tmp.path())).await;

    let state = result.expect("build_state must succeed with HOME pinned");
    let tool = state
        .tools
        .lock()
        .await
        .get("agent_config")
        .expect("agent_config must be registered (见上个用例的精确集合断言)");
    let abort_rx = never_abort_rx();
    let mut results = Vec::new();
    for agent_id in ["claude-code", "kimi-code", "opencode", "codex"] {
        results.push((
            agent_id,
            tool.execute(
                serde_json::json!({
                    "agent_id": agent_id,
                    "action": "edit",
                    "patch": {"theme": "dark"}
                }),
                abort_rx.clone(),
                kaya_core::llm::locale::Locale::ZhCn,
            )
            .await,
        ));
    }

    restore_env(saved);
    drop(_guard);

    for (agent_id, r) in results {
        let r = r.expect("headless edit 返回 host marker,不是 Err");
        assert!(r.output.starts_with("[host]"), "{agent_id}: {}", r.output);
        assert!(
            r.output.contains("手动编辑"),
            "{agent_id}: headless 拒绝必须引导用户手动编辑: {}",
            r.output
        );
        assert!(
            !r.output.contains("授权卡片"),
            "{agent_id}: 出现「授权卡片」说明 headless 没置上(走了桌面授权闸): {}",
            r.output
        );
        assert_eq!(
            r.metadata.as_ref().and_then(|m| m.get("editBlocked")),
            Some(&serde_json::json!("headless")),
            "{agent_id}: metadata 必须带 editBlocked=headless 标记"
        );
    }
    // 四个受支持 agent 的配置文件一个都不许被创建(env 已钉进
    // tempdir:codex 走 $CODEX_HOME/kaya.config.toml)。
    for rel in [
        ".claude/settings.json",
        ".kimi-code/config.toml",
        ".config/opencode/opencode.json",
        ".codex/kaya.config.toml",
    ] {
        assert!(
            !tmp.path().join(rel).exists(),
            "headless edit 不得写入任何字节: {rel}"
        );
    }
}

/// 可观测的「不发事件」断言:registry 里那支工具的 sink 是
/// build_state 内部占位的 RecordingSink,从外部拿不到 —— 这里按
/// llm_setup 的构造参数原样装一支(RecordingSink 占位 sink、空
/// conversation_id、headless=true),实测 edit 全程零事件、grants
/// 不落授权记录。与上一个用例互补:那个锁「真实装配的拒绝行为」,
/// 这个锁「headless 下 sink 不被触碰」(没人能响应授权卡,发了就是
/// 泄漏)。构造参数若与 llm_setup 漂移,由上一个用例兜住真实装配。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn headless_agent_config_edit_emits_no_grant_event() {
    let _guard = kaya_cli::ENV_LOCK.lock();
    let tmp = tempfile::tempdir().unwrap();
    let saved = pin_env(tmp.path());

    let sink = Arc::new(RecordingSink::default());
    // 逐项对齐 llm_setup.rs::build_state 的 agent_config 注册块。
    let tool = AgentConfigTool {
        home: tmp.path().to_path_buf(),
        kimi_home: tmp.path().to_path_buf(),
        codex_home: tmp.path().join(".codex"),
        grants: config_edit_grants::new_config_edit_grant_store(),
        sink: sink.clone(),
        conversation_id: String::new(),
        scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Strict)),
        headless: true,
    };
    let abort_rx = never_abort_rx();
    let edit = tool
        .execute(
            serde_json::json!({
                "agent_id": "claude-code",
                "action": "edit",
                "patch": {"theme": "dark"}
            }),
            abort_rx.clone(),
            kaya_core::llm::locale::Locale::ZhCn,
        )
        .await;
    // read 在 headless 下仍可用(被拒绝的只是写)。
    let read = tool
        .execute(
            serde_json::json!({"agent_id": "claude-code", "action": "read"}),
            abort_rx,
            kaya_core::llm::locale::Locale::ZhCn,
        )
        .await;

    restore_env(saved);
    drop(_guard);

    let r = edit.expect("headless edit 返回 host marker,不是 Err");
    assert!(r.output.starts_with("[host]"), "{}", r.output);
    assert!(r.output.contains("手动编辑"), "{}", r.output);
    assert!(
        sink.snapshot().is_empty(),
        "headless 不得发任何事件(没人能响应授权请求): {:?}",
        sink.snapshot()
    );
    assert!(
        !config_edit_grants::is_granted(&tool.grants, "", "claude-code"),
        "headless 永不写授权记录"
    );
    assert!(
        !tmp.path().join(".claude").join("settings.json").exists(),
        "headless edit 不得写入任何字节"
    );
    read.expect("headless read 仍可用");
}
