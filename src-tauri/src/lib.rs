mod agent_config;
mod agent_config_optimize_tauri;
mod agent_model_sync;
mod agent_observation_commands;
mod agent_observation_tauri;
mod supervision_observation;
mod supervision_tauri;
// 运行中 Agent 实例级运行时配置的执行侧(2026-10-29,spec §6):
// 写入前硬门槛 + 每 pane 单飞 + 固定错误码。契约类型在
// kaya_core::agents::runtime_config。
mod agent_runtime;
// 运行中 Agent 实例级运行时配置的 Tauri 命令壳与真实 PTY 会话
// (2026-10-29,spec §6/§7):IPC 入口 + 写入互斥 + 已验证状态覆盖。
mod agent_runtime_config_tauri;
mod agent_tune_tauri;
mod agents_tauri;
mod app_info;
mod app_log_tauri;
mod audit_judge_tauri;
mod audit_tauri;
mod auth_deep_link;
mod auth_refresh;
mod auth_region;
mod auth_state;
mod auth_tauri;
mod model_discovery;
mod model_library;
#[cfg(feature = "isolated-test")]
mod verify_cold_negative;
#[cfg(all(feature = "isolated-test", target_os = "macos"))]
mod verify_cold_negative_commands;
#[cfg(feature = "isolated-test")]
mod verify_g2_feed_gap;
#[cfg(feature = "isolated-test")]
mod verify_g2_quiet_calibration;
#[cfg(feature = "isolated-test")]
mod verify_g2_safety;
#[cfg(feature = "isolated-test")]
mod verify_g2_shadow_projection;
#[cfg(feature = "isolated-test")]
mod verify_slow_discovery;
#[cfg(feature = "isolated-test")]
mod verify_wait_probe;
// 供应商连通性自检(2026-10-20 批次一 Task 7):model_provider_test_connection。
// 语义照 CC Switch `stream_check.rs` —— 任何 HTTP 响应都算端点可达。
mod model_test_connection;
// 用量探测命令壳(2026-10-12 设置页重设计 Task 7):model_usage_probe。
mod model_usage;
// IM channel 桌面接线(2026-08-21 Task 7):channel start/stop/status。
mod channel_tauri;
mod chat_models_tauri;
mod codex_interaction;
mod codex_live_seam;
mod codex_projects;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod codex_remote;
mod codex_runtime_tauri;
mod compact_tauri;
mod coordination_local_source_tauri;
mod coordination_plan_tauri;
mod coordination_proactivity_tauri;
mod coordination_scheduler_tauri;
mod coordination_tauri;
mod debug_tauri;
mod fullscreen_watchdog;
// 模型网关 Phase 1(Task 9,2026-10-13):GatewayState 壳 + 六命令 +
// RouteSnapshot 推送(实现在 kaya-core gateway 模块,本文件是壳)。
mod gateway_tauri;
mod git_project_tauri;
mod history_tauri;
mod image_attachments_tauri;
mod interaction_watch_tauri;
#[cfg(all(target_os = "macos", feature = "isolated-test"))]
mod isolated_pty_sandbox;
mod isolated_test;
// 2026-11-10 桌面全链路验收(Task 2,设计 §6):verify trace scope —— 经既有
// app_log_append 的 verify_scope 分支把动作元数据关联进 app_log;
// 不新增 IPC 命令或 capability。
mod verify_trace;
// LiteLLM vision 蒸馏快照的 Rust 侧查表(与 TS `imageCapability.ts` 同源)。
mod litellm_vision;
mod locale_tauri;
mod menu_tauri;
mod native_gateway_chat;
pub use kaya_core::llm;
mod llm_commands;
mod peer_tauri;
// 供应商目录命令壳(2026-10-16 模型供应商分层重构 Task 3):
// provider_catalog_list,目录合并视图在 kaya-core catalog 模块。
mod provider_catalog;
// 供应商 OAuth(Phase 3 Task 3):凭据解析(resolve_bearer)与 flow 命令。
mod provider_auth;
mod provider_chat;
mod provider_oauth;
mod proxy_tauri;
pub(crate) mod pty_host_client;
mod pty_tauri;
mod remote_config;
mod repo_digest_tauri;
mod scrollback_replay_tauri;
// 远程控制(云中继)Phase 1 任务 1-D(2026-09-15):remote enable/disable/
// status/set_device_name + 远程运行时(对齐 channel 生命周期先例)。
mod remote_tauri;
mod search_providers;
mod secret_tauri;
mod update_channels;
mod update_check;
mod updater_install;
// Token 用量统计(2026-10-21,Task 6):usage_stats_query 查询命令壳,
// 实现在 kaya_core::usage_stats。
mod usage_stats_tauri;
mod usage_tauri;
// 云端 Token 用量上传(2026-10-26):持久状态 / 游标 / 账号与撤销隔离 +
// 跨进程文件锁 + HTTP 摄入(注册 / 批次 / 回填)+ 后台 worker +
// 三条命令(usage_upload_get_status / _set_enabled / _sync_now)。
mod usage_upload_tauri;

// 2026-11-10 桌面全链路验收(Task 1,设计 §5.1):dev-only 嵌入式 WebDriver
// 注册模块。整个模块只在 isolated-test feature 下编译;注册本身再受
// 完整 isolated 身份闸(isolated_test::in_memory_backend_allowed)约束,
// 端口只来自 supervisor 交接的 TAURI_WEBDRIVER_PORT,永不回退默认 4445。
#[cfg(feature = "isolated-test")]
mod verify_webdriver;

use std::sync::Arc;
use tauri::{Emitter, Manager};

/// Round-119 review pass: test-only HOME serialization lock shared
/// across the `src-tauri` crate. Without this, the per-module
/// `HOME_LOCK` constants in `pty_tauri::round_89_tests` and
/// `history_tauri::tests` were independent mutexes — `cargo test
/// --workspace --lib` runs the round-89 scrollback tests and the
/// history tests in parallel, and a test in module A that holds
/// module-A's lock could still observe module-B's test mutating
/// `HOME`. The downstream effect was `install_session_zshrc` (called
/// from `round_82_tests` *without* any lock) reading a HOME that
/// didn't match its own temp dir, then `create_dir_all` raising
/// `os error 22 (EINVAL)` for a path that no longer exists. Sympton
/// in the parallel run: `append_scrollback_creates_parent_dir_if_missing`
/// sees `scrollback_path_for_tab(...).exists() == false` because the
/// file was written to a different HOME that the test's `HomeGuard`
/// already cleaned up. Single shared lock closes the gap.
#[cfg(test)]
pub(crate) static HOME_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

#[cfg(test)]
mod test_support;

/// 关掉 macOS press-and-hold 重音弹窗(vim hjkl 长按修复的配套)。
///
/// 长按 l / e / a 等带重音变体的拉丁键时,WKWebView 的文本输入链
/// (overlay 是真 textarea,走 NSTextInputClient)会触发系统重音候选窗
/// (ł ĺ ľ 三选一),把长按变成"弹窗等选择"而不是连续输入。原生终端
/// (iTerm2 / Terminal.app)主视图不走 NSTextInputClient,没这问题。
///
/// 修:向 app 的 NSUserDefaults **registration domain** 注册
/// `ApplePressAndHoldEnabled = false`:
///   - registration domain 是搜索链最低优先级 fallback —— 用户若显式
///     `defaults write` 设过该 key(app domain / NSGlobalDomain),用户
///     设置优先,我们的注册不覆盖;
///   - 注册只在运行时有效,不落盘,不改用户的 defaults 数据库。
///
/// 副作用(刻意接受):app 内所有文本框(含 chat composer)长按拉丁字母
/// 变为系统 repeat 而不是弹重音窗 —— 跟其他 macOS 终端行为一致。
///
/// macOS-only(Windows 移植 Phase 0, 2026-08-24):press-and-hold 是
/// WKWebView/macOS 的文本输入行为,Windows 无对应物,整函数 cfg 掉。
#[cfg(target_os = "macos")]
fn disable_press_and_hold() {
    use objc2::runtime::AnyObject;
    use objc2_foundation::{ns_string, NSDictionary, NSNumber, NSUserDefaults};

    let defaults = NSUserDefaults::standardUserDefaults();
    let value = NSNumber::new_bool(false);
    // NSNumber 是 NSObject 子类,跟 AnyObject 同为 opaque ObjC 对象指针,
    // 布局相同;这里把 &NSNumber 按 &AnyObject 组字典。
    let value_any: &AnyObject = unsafe { &*(&*value as *const NSNumber as *const AnyObject) };
    let dict = NSDictionary::from_slices(&[ns_string!("ApplePressAndHoldEnabled")], &[value_any]);
    // SAFETY: dict 的 value 实为 NSNumber(NSObject 子类),符合
    // registerDefaults 对 NSDictionary<NSString, AnyObject> 的要求。
    unsafe { defaults.registerDefaults(&dict) };
}

#[cfg(all(test, target_os = "macos"))]
mod press_and_hold_tests {
    /// registration domain 注册后,读回 ApplePressAndHoldEnabled 应为 false。
    /// 注意:registration domain 是最低优先级 fallback —— 如果运行测试的
    /// 机器在 app domain / NSGlobalDomain 显式设过这个 key(例如
    /// `defaults write -g ApplePressAndHoldEnabled -bool true`),
    /// 读回的会是用户的 true,此测试会失败。这是刻意行为:用户的显式
    /// 设置永远优先,测试锁的是"我们注册的 fallback 值是 false"。
    #[test]
    fn registers_apple_press_and_hold_disabled() {
        super::disable_press_and_hold();
        let defaults = objc2_foundation::NSUserDefaults::standardUserDefaults();
        assert!(
            !defaults.boolForKey(objc2_foundation::ns_string!("ApplePressAndHoldEnabled")),
            "ApplePressAndHoldEnabled 应注册为 false(若本机显式设过 true 则忽略此失败)"
        );
    }
}

/// 最小 stderr logger(2026-08-22 IM channel 排障):open-lark 用
/// `log` facade 打日志,进程此前无 logger 全部丢弃,「飞书推没推
/// 帧 / REST 出没出请求」无从观测。只放行 open_lark target 的边界
/// 日志,其余 crate 只放行 Warn+,避免 reqwest/tauri 的 info 噪声。
/// `log::set_logger` 进程内只能调一次,失败(理论不可达)静默。
///
/// 2026-08-23 review Fix:open-lark 0.13.2 的 Debug 日志不全是边界行
/// —— dispatcher/mod.rs `debug!("{context:?}")` 会把 WS 事件 payload
/// 全量(含消息正文)打出来,core/http.rs `Req/Res` 与
/// improved_response_handler.rs `Raw response` 会打 HTTP 原始
/// 请求/响应(含 token 响应)。Debug/Trace 级一律过
/// [`open_lark_log_allowed`] 的内容白名单,只放行不含 payload 的
/// 边界行;Info/Warn/Error 不过滤(实测这些级别只打状态与错误对象)。
///
/// 2026-08-23 review 二轮:WS 侧日志源已随 `websocket` feature 一并
/// 移出二进制(kaya-core Cargo.toml 只留 `im` feature,ws_client /
/// dispatcher / frame_handler 模块不再编译),下方两条白名单前缀对应
/// 的日志行实际不可达。过滤本身仍必要 —— REST 侧 `Raw response` /
/// `Req:` / `Res:` Debug 行仍会泄露 token 响应;白名单保留作防御
/// (feature 将来重新打开时边界行立即可观测,无需再改过滤逻辑)。
struct OpenLarkLogger;

/// open-lark Debug/Trace 日志放行前缀(2026-08-23 review Fix):只含
/// 连接与帧边界行 —— 「connected to {url}」(ws_client/client.rs)与
/// 「Received data frame - type/msg_id/trace_id」(frame_handler.rs,
/// 只有帧头三元组,不含 payload)。2026-08-23 起这两条来自 WS 侧
/// 模块,随 `websocket` feature 移除后不再编译进二进制(见
/// OpenLarkLogger 注释),保留为防御性白名单。
const OPEN_LARK_SAFE_PREFIXES: &[&str] = &["connected to", "Received data frame -"];

/// open_lark target 的单条日志是否放行:Info 及以上(数字更小)放行;
/// Debug/Trace 只放行 [`OPEN_LARK_SAFE_PREFIXES`] 白名单前缀(其余
/// Debug 会泄露事件 payload / HTTP 原始响应,见 OpenLarkLogger 注释)。
/// 抽纯函数便于单测(log::Record 构造繁琐)。
fn open_lark_log_allowed(level: log::Level, msg: &str) -> bool {
    level <= log::Level::Info || OPEN_LARK_SAFE_PREFIXES.iter().any(|p| msg.starts_with(p))
}

impl log::Log for OpenLarkLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        if metadata.target().starts_with("open_lark") {
            metadata.level() <= log::Level::Debug
        } else {
            metadata.level() <= log::Level::Warn
        }
    }
    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let msg = record.args().to_string();
        if record.target().starts_with("open_lark") && !open_lark_log_allowed(record.level(), &msg)
        {
            return;
        }
        eprintln!("[{}] {}: {}", record.level(), record.target(), msg);
    }
    fn flush(&self) {}
}

fn init_open_lark_logger() {
    static LOGGER: OpenLarkLogger = OpenLarkLogger;
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(log::LevelFilter::Debug);
    }
}

#[cfg(test)]
mod open_lark_logger_tests {
    /// 2026-08-23 review Fix 回归锁:open-lark 0.13.2 的 Debug 日志会把
    /// WS 事件 payload 全量(dispatcher 「{context:?}」)与 HTTP 原始
    /// 响应(「Raw response」/「Req/Res」)打出来 —— 只放行连接/帧
    /// 边界行,payload 级 Debug/Trace 必须拦截;Info/Warn/Error 放行。
    #[test]
    fn open_lark_debug_payload_lines_are_filtered() {
        use super::open_lark_log_allowed as allowed;
        // 边界行:Debug 也放行(排障「飞书推没推帧」就靠这两行)。
        assert!(allowed(log::Level::Debug, "connected to wss://x"));
        assert!(allowed(
            log::Level::Debug,
            "Received data frame - type: event, message_id: m, trace_id: t"
        ));
        // payload 级 Debug/Trace:必须拦截(消息正文 / HTTP 原始响应)。
        assert!(!allowed(log::Level::Debug, "EventContext { event: ... }"));
        assert!(!allowed(log::Level::Debug, "Raw response: {\"code\":0}"));
        assert!(!allowed(log::Level::Debug, "Req:ApiRequest { ... }"));
        assert!(!allowed(log::Level::Trace, "Received frame: Frame { ... }"));
        // Info/Warn/Error 不过滤(实测只打状态与错误对象)。
        assert!(allowed(log::Level::Info, "connected to wss://x"));
        assert!(allowed(log::Level::Warn, "No event processor found"));
        assert!(allowed(log::Level::Error, "Failed to send ping message"));
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // 2026-08-22 IM channel fix:必须先于任何 TLS 使用执行。依赖图把
    // rustls 的 `ring` 与 `aws-lc-rs` 特性**同时**打开(reqwest 0.12 的
    // rustls-tls 拉 ring;rig-core → reqwest 0.13 / quinn 拉 aws-lc-rs),
    // rustls 在歧义时拒绝自动选 provider —— reqwest / hyper-rustls 内部
    // 显式指定所以不受影响,但飞书 WS(open-lark → tokio-tungstenite)走
    // 裸 ClientConfig::builder(),每次连接线程直接 panic("Could not
    // automatically determine the process-level CryptoProvider")。bot
    // future panic 后 wrapper 记不到 last_error,UI 还显示「运行中」。
    // 选 ring(与 reqwest 0.12 rustls-tls 的默认选择一致);已装时忽略
    // 失败(进程内只允许 install 一次,重入无害)。
    let _ = rustls::crypto::ring::default_provider().install_default();
    // open-lark WS 帧级日志(2026-08-22 IM channel 排障):SDK 内部用
    // log facade 打 connected / Received data frame 等关键边界,进程
    // 此前没有任何 logger → 「飞书到底推没推帧」完全不可见。挂最小
    // stderr logger(open_lark target 只放行不含 payload 的边界行,
    // 2026-08-23 review Fix;其余 crate 只放行 Warn+,避免
    // reqwest/tauri 噪声)。
    init_open_lark_logger();

    // Task 2 (2026-08-09, terminal_read): one shared store — PtyState
    // (writer), LLMState (reader, Task 5), set_tab_cwd command (cwd).
    let terminal_history = kaya_core::pty::new_terminal_history_store();
    // P1 (2026-08-16, terminal_write): 写入通道 store 与授权表,同
    // history store 模式 —— PtyState 注册/注销,LLMState(terminal_write
    // 工具)消费。
    let terminal_writers = kaya_core::pty::TerminalWriterStore::new();
    let control_grants = kaya_core::llm::control_grants::new_control_grant_store();
    // P2-F1 (2026-08-17, agent_config edit 授权闸):按 (conversation, agent)
    // 的授权表 —— PtyState(agent_config_edit_respond 回写)与 LLMState
    // (agent_config 工具校验)共享。
    let config_edit_grants = kaya_core::llm::config_edit_grants::new_config_edit_grant_store();
    // idle 回填通道(2026-08-21):per-tab「当前空闲 + 画面指纹」共享状态,
    // 常驻 watcher loop 写入,interaction_idle_now 命令读出。
    let interaction_idle: interaction_watch_tauri::InteractionIdleStore = Default::default();
    // 远程访问 1-D(2026-09-15):watcher 事件出口的动态注册表 —— watcher
    // fanout 的固定第三槽位,远程 RemoteAgentSink 随 remote enable/disable
    // 注册/摘除(remote_tauri 经 State 访问)。
    let agent_status_registry =
        std::sync::Arc::new(interaction_watch_tauri::AgentStatusSinkRegistry::new());
    // v2.4.0(2026-09-23):运行中 agent 统一实时状态注册表 —— watcher 事件
    // 经 RegistrySink(常驻第四槽)写入,LLM 三入口回合注入/快照命令读出。
    let agent_state_registry = kaya_core::agents::state_registry::new_agent_state_registry();
    let observation_state = std::sync::Arc::new(
        agent_observation_commands::AgentObservationState::new(&terminal_writers),
    );
    let builder = tauri::Builder::default()
        // Round-137 review 修复:Windows/Linux 上 scheme 唤起默认会**新起
        // 进程**,两个进程共享 keychain 并发打严格 rotation 的 /auth/refresh,
        // 第二个请求被服务端判重放 → RevokeFamilyByUserApp 把整个 family
        // 踢下线。single-instance 保证只有一个进程:第二进程把 argv
        // (含 kaya:// URL)转发给已运行实例后退出,我们在这个回调里转给
        // deep-link 同一处理管线并聚焦主窗口。必须在其他 plugin 之前注册
        // (插件约定)。
        //
        // macOS 的真实语义(2.4.3,round-2 review 修正 —— **不是** no-op):
        // 插件 setup 阶段 connect `/tmp/{identifier}_si.sock`,命中已运行
        // 实例则转发 argv 后 `std::process::exit(0)` —— 同 identifier 的
        // 第二进程**静默退出**(无窗口、无提示)。prod .app 在跑时再
        // `npm run tauri:dev` 不受影响(identifier com.kaya.dev ≠
        // com.kaya,socket 不同);但 plain `npm run tauri dev`(base conf,
        // com.kaya)在 prod 在跑时第二进程会直接静默退出。下面回调里的
        // eprintln 是首实例侧唯一能看到的「第二进程来过」的痕迹(退出
        // 发生在插件内部,第二进程自身来不及打日志)。
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            // 第二进程转发完 argv 后已被插件 exit(0)(见上方注释)——
            // 这行是排查「dev 进程神秘静默退出」的唯一线索。只记个数,
            // 不记内容(argv 可能含带 token 的 kaya:// URL)。
            eprintln!(
                "[single-instance] second instance forwarded {} argv item(s) then exited",
                argv.len()
            );
            auth_tauri::forward_argv_deep_links(app, &argv);
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_deep_link::init())
        // 2026-10-01 一键更新:官方 updater 插件(只用 Rust 侧 UpdaterExt,
        // 前端经 updater_install.rs 的自有命令调用,不加 capabilities 权限)。
        // pubkey/endpoints 在 tauri.*.conf.json 的 plugins.updater;**缺配置**
        // (pubkey 无 serde default)会让插件 init 失败 → app 启动即报错,
        // 四份 conf 必须都带上(pubkey 同一把,endpoints cn/intl 各自
        // latest.json;2026-10-04 起只指官网,刻意不留 GitHub 兜底——
        // Release 上的 .app.tar.gz 是未签名产物,装它等于装未签名包)。
        // pubkey 内容非法不在 init 期炸(插件只做透传),
        // 会在首次 check() 验签时报错(UI 错误态 + 浏览器兜底,
        // 2026-10-01 review A-#1 精度修正)。
        .plugin(tauri_plugin_updater::Builder::new().build());

    builder
        .manage(pty_tauri::PtyState::new(
            terminal_history.clone(),
            terminal_writers.clone(),
            control_grants.clone(),
            config_edit_grants.clone(),
        ))
        .manage(interaction_idle.clone())
        .manage(agent_status_registry.clone())
        .manage(agent_state_registry.clone())
        .manage(observation_state.clone())
        // 每 pane 单飞的运行时配置执行器(2026-10-29,spec §6.2):同一
        // tab 至多一个在途执行,跨命令调用共享同一份在途状态。
        .manage(std::sync::Arc::new(agent_runtime::RuntimeExecutions::new()))
        // Task 2 (2026-08-09): managed as a standalone resource too, so
        // the Task 3 `set_tab_cwd` command can take
        // `State<'_, TerminalHistoryStore>`; Task 5 will Arc-clone it
        // into LLMState.
        .manage(terminal_history.clone())
        .manage(git_project_tauri::GitProjectCacheState::new())
        .manage(auth_tauri::AuthState::new(cfg!(debug_assertions)))
        .manage(audit_judge_tauri::JudgeRequests::default())
        // IM channel(Task 7,2026-08-21):v1 单实例运行时句柄,
        // 启动由前端驱动:Settings 手动 start,或 boot 时检测到此前启用过
        // 渠道自动拉起(2026-08-22,startChannelFromStore);stop 仍显式。
        .manage(channel_tauri::ChannelState::new())
        // 远程访问 1-D(2026-09-15):远程运行时单实例句柄;boot 自动拉起
        // 与登录态自愈由 setup 尾部的 spawn_remote_auth_watch 负责。
        .manage(remote_tauri::RemoteState::new())
        .setup(move |app| {
            // Round-137 review-6: cfg!(debug_assertions) default is prod for
            // release builds, so any path that reads state.staging before
            // auth_start_wechat fires (paste-token / boot refresh / deep-link
            // w/o pending_login) routes to prod. Use bundle identifier as the
            // authoritative staging signal: com.kaya.dev → staging,
            // com.kaya → prod. The frontend's auth_start_wechat will overwrite
            // this with its own value via state.staging.store().
            // code-review round(intl 线):staging 判定必须覆盖 intl 标识符 ——
            // com.kaya.intl.dev → staging、com.kaya.intl → prod。判定抽到
            // auth_region::staging_from_identifier(纯函数 + 全矩阵单测 +
            // 四 conf 一致性 tripwire),避免这里内联再漏掉 intl 线。
            //
            // Round-5 review 修复:store 必须放在闭包**第一行**(在任何
            // 读盘 / block_on 之前)。single-instance 插件的 socket listener
            // 在 plugin setup 阶段就接受连接,本闭包运行期间被 scheme 唤起
            // 转发的 kaya-dev:// 深链会立刻读 state.staging;原位(下方
            // load_consumed_fragments 读盘之后)给该窗口留了一次磁盘 I/O
            // 的时长,staging release 构建(com.kaya.dev + release →
            // debug_assertions=false)下构造初值是 false,窗口内深链拿
            // staging token 打 prod /auth/refresh → 401 登录失败。纯原子
            // store 无 I/O,提前后窗口缩到趋近零。
            // 残余(已接受的启动 micro-gap):socket 在 plugin setup 阶段
            // 即接受连接,本闭包第一行之前到达的深链仍读构造默认值 ——
            // 亚毫秒级,无法在应用层再提前,接受。
            let identifier = app.config().identifier.clone();
            secret_tauri::configure_dev_profile_for_identifier(&identifier);
            // isolated-test boot fail-closed:manifest env 存在但身份非法时在此
            // 拒绝启动,早于 proxy / 网关 / secret 等一切 I/O 初始化;非
            // isolated-test 构建为空操作,普通 dev 行为不变。
            #[cfg(feature = "isolated-test")]
            crate::isolated_test::validate_isolated_test_runtime_at_boot()
                .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
            #[cfg(feature = "isolated-test")]
            crate::verify_webdriver::init_if_allowed(app.handle())?;
            let staging_from_id = auth_region::staging_from_identifier(&identifier);
            let region_from_id = auth_region::Region::from_identifier(&identifier);
            if let Some(state) = app.try_state::<auth_tauri::AuthState>() {
                state.staging.store(staging_from_id, std::sync::atomic::Ordering::Relaxed);
                state.region.store(region_from_id.as_u8(), std::sync::atomic::Ordering::Relaxed);
            }

            // 代理必须在首个网络 client 构造前同步就绪；加载失败保持 Unavailable，
            // 绝不给 Tavily / auth / channel / gateway 等留下 direct 窗口。
            let proxy_home = kaya_core::pty::env::get_home_dir()
                .expect("desktop app requires $HOME (or %USERPROFILE% on Windows) to be set");
            proxy_tauri::bootstrap(&proxy_home, region_from_id, staging_from_id);

            // 模型网关 Phase 1(T9):GatewayState 壳。identifier 即 owner
            // variant(§14.5:dev / prod / intl 全局互斥);home 单点
            // `pty::env::get_home_dir`(与下方 LLMState 同一来源与缺省
            // panic 语义)。boot 对账(§14.3)与启用时的监听拉起在 setup
            // 尾部 `spawn_gateway_boot` 异步执行(T11),不阻塞启动。
            app.manage(gateway_tauri::GatewayTauriState::new(
                kaya_core::pty::env::get_home_dir()
                    .expect("desktop app requires $HOME (or %USERPROFILE% on Windows) to be set"),
                identifier.clone(),
            ));

            // 启动时仅准备系统入口的校验和网关凭据桥。首次对话按需创建宿主。
            let codex_gateway_bridge = app
                .state::<gateway_tauri::GatewayTauriState>()
                .consumer_bridge();
            let codex_runtime_state = codex_runtime_tauri::CodexRuntimeState::new(
                proxy_home.clone(),
                codex_gateway_bridge,
            );
            // 后台只读预热 sidecar 摘要缓存（零触网、不启进程），避免首次点开「决策与执行」时等待哈希。
            codex_runtime_state.spawn_sidecar_prewarm();
            codex_runtime_state.attach_account_revoker(&app.state::<auth_tauri::AuthState>());
            app.manage(codex_runtime_state);

            // 2026-08-09: 原生菜单 —— 自定义项(关于/检查更新/设置/快捷键/
            // IM 渠道/Agents/产品文档)统一 emit "menu://action" 给前端路由;
            // PredefinedMenuItem 系统项(Services/隐藏/退出/编辑/窗口)
            // 由 macOS 自动本地化。(2026-08-23 review 修复:MENU_ID_AGENTS
            // 此前漏在白名单外,原生菜单「Agents…」点击静默无效。)
            let menu = menu_tauri::build_menu(app.handle())?;
            app.set_menu(menu)?;

            // 2026-09-05 全屏半黑自愈:启动即恢复全屏(macOS 窗口恢复)时
            // 没有 Resized 边沿可挂,2.5s 后补一次几何校验(模块注释有
            // 完整背景:webview 帧/合成层在特定显示器时序下可能卡在
            // 窗口化尺寸,下半屏黑)。2026-10-10 起 Windows 同样挂这个
            // 启动检查(WebView2 controller bounds 与 client rect 失步,
            // 全屏/最大化底部裁切)。非 mac 非 win 为 no-op。
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            {
                use tauri::Manager;
                if let Some(w) = app.handle().get_webview_window("main") {
                    fullscreen_watchdog::schedule_launch_check(w);
                }
            }
            app.on_menu_event(|app, event| {
                let id = event.id().0.as_str();
                if matches!(
                    id,
                    menu_tauri::MENU_ID_ABOUT
                        | menu_tauri::MENU_ID_CHECK_UPDATE
                        | menu_tauri::MENU_ID_SETTINGS
                        | menu_tauri::MENU_ID_SHORTCUTS
                        | menu_tauri::MENU_ID_CHANNEL
                        | menu_tauri::MENU_ID_AGENTS
                        | menu_tauri::MENU_ID_QUIT_STOP_TERMINALS
                        | menu_tauri::MENU_ID_DOCS
                ) {
                    let _ = app.emit("menu://action", id);
                }
            });
            // P2-2/P3 辅助:显式打印 identifier + staging 终态。`npm run tauri dev`
            // (裸,prod identifier)是已声明的不支持流 —— 前端因 .env.development
            // 仍判 STAGING=true,Rust 是 prod,token 会落错 keychain。这行 log 让
            // 用户 / dogfood 一眼看到环境错配,不再静默漂移。
            eprintln!(
                "[auth] boot: identifier={} region={:?} staging={} users={} website={}",
                identifier,
                region_from_id,
                staging_from_id,
                auth_region::users_base(region_from_id, staging_from_id),
                auth_region::website_base(region_from_id, staging_from_id),
            );

            // Round-2 review 修复:持久化 consumed-fragments 去重表必须
            // 紧随 staging store 之后、其余 setup 工作(尤其
            // ConversationStore::new_persistent 的 block_on 读盘)之前加载
            // —— single-instance 插件的 socket listener 在 plugin setup
            // 阶段就已接受连接,本闭包运行期间被 scheme 唤起转发的深链
            // (forward_argv_deep_links → handle_deep_link_url)会读这张表;
            // 放在尾部会让该窗口期内的深链漏过第二道 7 天去重闸。
            // AuthState 已在上面的 .manage() 注册,此处可安全取 state。
            auth_tauri::load_consumed_fragments_into_state(app.handle());
            auth_tauri::load_persisted_provider_into_state(app.handle());

            let mut llm_state = {
                use llm::conversation::ConversationStore;
                use llm::state::LLMState;
                use llm::tool_registry::ToolRegistry;
                use llm::tools::{list_dir, probe_env, run_shell};

                // No startup-time LLM client is constructed. The actual
                // client is built per-turn in `llm_chat` from the
                // user's current Settings (api_key, base_url, model).
                // The historical `DeepSeekProvider::new(DEEPSEEK_API_KEY,
                // DEEPSEEK_BASE_URL)` startup path was dead code —
                // removed 2026-06-17 alongside the runtime-env
                // retirement. See
                // docs/superpowers/specs/2026-06-17-openai-compatible-llm-design.md
                // §5.1 for context.

                // Conversation persistence: load any existing conv files
                // from ~/.kaya/conversations/c_*.json into
                // the in-memory store, then spawn a single-writer task
                // that drains an mpsc channel of snapshot jobs. The
                // writer stays alive for the app's lifetime — its
                // receiver is taken from the store at spawn time.
                //
                // Tauri's setup is sync, so we use the runtime handle
                // to block_on the async construction. The writer task
                // is spawned onto the same runtime and lives until
                // process exit.
                tauri::async_runtime::block_on(async {
                    // Same convention as the CLI (kaya-cli/src/llm_setup.rs):
                    // home 走单点 `pty::env::get_home_dir`(Windows 移植
                    // Phase 1a:$HOME → %USERPROFILE%)。Both surfaces
                    // resolve ~/.kaya/{config,conversations,
                    // audit,debug,history} from the same source so the
                    // desktop app and the CLI see identical paths. The
                    // macOS-only `dirs_next::home_dir` indirection is
                    // gone as of 2026-06-22 — see kaya-cli for the
                    // same change with the regression tests that lock
                    // the path.
                    let home_path = kaya_core::pty::env::get_home_dir()
                        .expect("desktop app requires $HOME (or %USERPROFILE% on Windows) to be set");
                    let home_str = home_path.to_string_lossy().into_owned();
                    // v3.0.7 安全审计 V1:~/.kaya 根与已知子目录此前按
                    // umask 落成 0755(同机其它用户可遍历),boot 时统一
                    // 收紧到 0o700(Unix-only;只碰目录不碰文件)。best-effort:
                    // 收紧失败记日志不阻断启动(只读挂载等异常布局)。
                    if let Err(e) = kaya_core::data_root::ensure_secure_root() {
                        eprintln!("kaya: data root permission tightening failed (non-fatal): {e}");
                    }
                    let conv_dir = home_path.join(".kaya").join("conversations");
                    let _ = std::fs::create_dir_all(&conv_dir);
                    // Product self-knowledge (2026-08-16): sync the embedded
                    // bilingual user manual to ~/.kaya/docs/PRODUCT.md (under
                    // the trusted-read root) so the LLM can grep/read it when
                    // the user asks about kaya itself. Non-fatal on error —
                    // chat still works without the manual.
                    if let Err(e) = kaya_core::product_doc::sync_product_doc(&home_path) {
                        eprintln!("kaya: product doc sync failed (non-fatal): {e}");
                    }
                    // 2026-10-19(全量目录 Task 10):claude 的 `--settings`
                    // 启动隔离文件 boot 兜底 —— 内置 launch 命令恒带
                    // `claude --settings "$HOME/.kaya/agents/claude/settings.json"`,
                    // 路径必须始终存在且是合法 JSON 对象(缺失 / 内容坏会让
                    // kaya 启动的 claude 会话起不来)。已有真实内容绝不
                    // clobber;失败只 warn 不阻断启动(下一轮 boot / apply
                    // 自然重试)。
                    if let Err(e) = agent_config::ensure_claude_launch_settings(&home_path) {
                        eprintln!("kaya: claude launch settings ensure failed (non-fatal): {e}");
                    }
                    let conversations =
                        ConversationStore::new_persistent(conv_dir.clone()).await;
                    let _writer_handle = conversations.spawn_persistence_writer();
                    // _writer_handle dropped: the task is self-contained
                    // (loops until the channel closes, which never
                    // happens for the store's lifetime). Dropping the
                    // JoinHandle doesn't stop the task.

                    let mut tools = ToolRegistry::new();
                    tools.register(Arc::new(probe_env::ProbeEnvTool));
                    let scrub_level =
                        Arc::new(tokio::sync::Mutex::new(llm::scrub::ScrubLevel::Balanced));

                    // Trusted-read-root (2026-06-17): the LLM can read
                    // file content under ~/.kaya/ via
                    // cat / head / tail / grep / awk / sed -n / bat /
                    // view. The path is `~` already expanded so the
                    // policy gate doesn't have to know about tilde.
                    let trusted_root =
                        format!("{}/.kaya", home_str.trim_end_matches('/'));

                    // Round-7 (2026-06-23): use the canonical helpers
                    // exported from `kaya_core::pty::*` instead of
                    // inlining `std::env::var` / `current_dir` fallbacks.
                    // The CLI uses the same helpers in
                    // `crates/kaya-cli/src/llm_setup.rs`, so any future
                    // change (e.g. new SHELL fallback path) stays in
                    // lockstep across both apps.
                    //
                    // `resolve_yh_cwd(None)` returns `~/.kaya`
                    // when no `run_shell.cwd` is configured (was `/tmp`
                    // before — caused probe_env to report different cwd
                    // between the Tauri app and CLI on the same machine).
                    let run_shell_cwd = kaya_core::pty::resolve_yh_cwd(
                        read_run_shell_cwd_from_config(&home_path).as_deref(),
                    );
                    let policy_context = llm::policy::PolicyContext {
                        home: home_str.clone(),
                        cwd: run_shell_cwd.clone(),
                        trusted_root: trusted_root.clone(),
                        // 桌面 chat:用户看自己的 trusted root 是设计内,
                        // 敏感子树读限制只对 IM/远程回合生效(F3)。
                        restrict_sensitive_reads: false,
                    };

                    // Same for shell: `resolve_shell()` correctly handles
                    // `SHELL=""` (empty string, common when a parent shell
                    // exports `SHELL=` to clear it) by falling through to
                    // `/bin/zsh` → `/bin/bash`. The old inline
                    // `std::env::var("SHELL").unwrap_or(...)` returned
                    // `Ok("")` for the empty case, which `Command::new("")`
                    // turned into "exec format error" on every run_shell
                    // call (round-7 Angle C finding #2).
                    let shell = kaya_core::pty::resolve_shell();
                    let shell_for_state = shell.clone();
                    // Read timeout / output cap from ~/.kaya/config.toml
                    // if present so `kaya config set run_shell.timeout_secs 30`
                    // (the documented CLI command) actually takes effect on
                    // the desktop app. Falls back to the tool defaults when
                    // the file is missing or the keys are unset — matches
                    // the CLI's behavior in `crates/kaya-cli/src/llm_setup.rs`.
                    let (timeout_secs, output_cap_bytes) =
                        read_run_shell_caps_from_config(&home_path);

                    // —— Round-70 (2026-07-06) env capture ——
                    //
                    // Boot-time capture of the user's full env (nvm PATH,
                    // brew shellenv, JAVA_HOME, NODE_PATH, etc.). The
                    // Tauri .app is launched by launchd / Finder double-
                    // click with a launchd-minimal PATH that doesn't
                    // include nvm/brew/`~/.local/bin`, so without this
                    // capture the LLM's run_shell subprocess can't find
                    // `node` / `npm` / `brew` even though the user takes
                    // them for granted in their terminal.
                    //
                    // Each VALUE is scrubbed at `ScrubLevel::Strict`
                    // (= frontend "aggressive" preset = Tier 0 + Tier 1 +
                    // Tier 2 patterns) so secrets like `AWS_ACCESS_KEY_ID`
                    // become `[REDACTED:aws-access-key]` before they hit
                    // the subprocess. Belt-and-suspenders alongside the
                    // existing output-side scrubber — both layers use the
                    // same `scrub_text` function and the same placeholder
                    // format, so the LLM sees a consistent redaction
                    // story regardless of which layer caught it.
                    //
                    // Failure mode: if `zsh -l -c 'printenv -0'` fails
                    // (rc syntax error, PATH-empty exec failure), fall
                    // back to an empty HashMap — the subprocess then
                    // inherits whatever the parent process had (the
                    // pre-round-70 behavior). Same graceful-degradation
                    // path the CLI uses in `llm_setup.rs`.
                    let raw_env = kaya_core::pty::capture_user_env().unwrap_or_default();
                    // Round-127 (2026-07-18, user-reported tmux scroll
                    // regression): stash the boot-time env snapshot in
                    // the process-global OnceLock so the user-facing
                    // PTY (create_shell_session in pty_tauri.rs) can
                    // also read it. Previously only `LLMState::env_snapshot`
                    // used this — which left the shell tab with
                    // launchd's minimal env (no TERM, no brew PATH) and
                    // broke tmux scroll. The two consumers (LLM run_shell
                    // + user PTY) now share one `capture_user_env` call.
                    //
                    // `inherited_env()` is a separate Arc clone — the
                    // value-level scrub here is for the LLM's run_shell
                    // subprocess; the user-facing PTY reads the same
                    // HashMap (without per-value scrub, see comment in
                    // pty_tauri.rs::create_shell_session) since the
                    // user is the consumer and already sees their env.
                    kaya_core::pty::env::set_inherited_env(Arc::new(
                        raw_env
                            .iter()
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect(),
                    ));
                    let env_snapshot: Arc<std::collections::HashMap<String, String>> =
                        Arc::new(
                            raw_env
                                .into_iter()
                                .map(|(k, v)| {
                                    // 2026-10-08(P5):对 `key=value` 整体
                                    // scrub —— 逐值 scrub 丢 KEY 名上下文,
                                    // `AWS_SECRET_ACCESS_KEY` 的 40 位无前缀
                                    // 值(含 `/`)会原样进 env_snapshot。
                                    // 实现下沉 kaya-core::llm::scrub::
                                    // scrub_env_value(桌面 / CLI 共用)。
                                    let (new_value, redactions) =
                                        llm::scrub::scrub_env_value(&k, &v);
                                    if !redactions.is_empty() {
                                        eprintln!(
                                            "[YH-ENV] scrubbed env value for key {:?} \
                                             (categories: {:?})",
                                            k, redactions
                                        );
                                        (k, new_value)
                                    } else {
                                        (k, v)
                                    }
                                })
                                .collect(),
                        );

                    tools.register(Arc::new(run_shell::RunShellTool {
                        cwd: run_shell_cwd.clone(),
                        shell,
                        scrub_level: scrub_level.clone(),
                        // Clone first — ListDirTool below also needs
                        // the same PolicyContext (round-14 sandbox).
                        policy_context: policy_context.clone(),
                        timeout_secs,
                        output_cap_bytes,
                        env_snapshot: env_snapshot.clone(),
                    }));
                    // Round-14: ListDirTool now takes the same
                    // PolicyContext as RunShellTool — sandbox is the
                    // union of cwd / home / trusted_root. See
                    // `crates/kaya-core/src/llm/tools/list_dir.rs`
                    // for the rationale (enumeration is information
                    // disclosure; the audit judge's
                    // `reader-without-redaction` rule doesn't catch
                    // list_dir because it doesn't go through the
                    // scrubber).
                    tools.register(Arc::new(list_dir::ListDirTool {
                        policy_context: policy_context.clone(),
                        scrub_level: scrub_level.clone(),
                    }));

                    // Tavily HTTP client + search config. The client is built
                    // once at startup through the application-proxy-aware
                    // constructor; search_config starts empty (tavily: None)
                    // and is updated at runtime via the `update_search_config`
                    // Tauri command when the user configures their API key in
                    // Settings.
                    //
                    // 代理运行态不可用(配置损坏等)时 client 为 None:
                    // Tavily 工具本轮不注册,绝不静默退回直连;应用仍可启动
                    // 让用户在 Settings 里修复代理设置。
                    let tavily_http = llm::tools::tavily::client::TavilyClient::new()
                        .ok()
                        .map(Arc::new);
                    let search_config = Arc::new(parking_lot::RwLock::new(
                        llm::search_config::SearchProvidersConfig::default(),
                    ));

                    let mut state = LLMState::new(
                        conversations,
                        tools,
                        scrub_level,
                        trusted_root,
                        home_str.clone(),
                        search_config,
                        tavily_http,
                        policy_context,
                        run_shell_cwd,
                        shell_for_state,
                        timeout_secs,
                        output_cap_bytes,
                        env_snapshot,
                        // Task 5 (2026-08-09, terminal_read): Arc clone of
                        // the same store the PtyState dispatcher feeds —
                        // terminal_read reads what the user's tabs printed.
                        terminal_history.clone(),
                        // P1 (2026-08-16, terminal_write): 与 PtyState 共享的
                        // 写入通道 store 与授权表(terminal_write 工具消费)。
                        terminal_writers.clone(),
                        control_grants.clone(),
                        config_edit_grants.clone(),
                    );
                    state.coordination = initialize_coordination(&home_path, &home_str).await;
                    state
                })
            };
            // v2.4.0:换成 watcher 共享的注册表实例(new 里的是 CLI/测试用的空表)。
            llm_state.agent_state_registry = agent_state_registry.clone();
            if let Some(engine) = llm_state.coordination.as_ref() {
                observation_state.start(engine.device_id().to_owned(), terminal_writers.clone(), agent_state_registry.clone());
                let observed = observation_state.clone();
                engine.set_native_observer(std::sync::Arc::new(move |instance| observed.native(instance)));
                let observed = observation_state.clone();
                engine.set_state_projection_observer(std::sync::Arc::new(move |instance| observed.projection(instance)));
            }

            let revoke_coding = llm_state.coordination_coding_mode.clone();
            let revoke_requests = llm_state.coordination_coding_requests.clone();
            app.state::<auth_tauri::AuthState>().set_coordination_revoker(std::sync::Arc::new(move || {
                let mut revision = revoke_requests.lock().unwrap_or_else(|error| error.into_inner());
                *revision = revision.saturating_add(1);
                revoke_coding.store(false, std::sync::atomic::Ordering::SeqCst);
            }));
            let app_for_remote_revoke = app.handle().clone();
            app.state::<auth_tauri::AuthState>().set_remote_revoker(std::sync::Arc::new(move || {
                if let Some(remote) = app_for_remote_revoke.try_state::<remote_tauri::RemoteState>() {
                    remote.stop_and_clear_sync(&app_for_remote_revoke);
                }
            }));
            llm_state.coordination_login_access = coordination_tauri::coordination_login_access_probe(
                app.state::<auth_tauri::AuthState>().snapshot.clone(),
                llm_state.coordination_coding_mode.clone(),
                llm_state.coordination_coding_requests.clone(),
            );

            app.state::<codex_runtime_tauri::CodexRuntimeState>().spawn_idle_reaper(
                llm_state.coordination.as_ref().map(|engine| engine.projects().clone()),
            );
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            codex_remote::install(
                app.handle(),
                &app.state::<codex_runtime_tauri::CodexRuntimeState>().host(),
                llm_state.turn_lifecycle.clone(),
            );
            codex_interaction::install(
                app.handle(),
                &app.state::<codex_runtime_tauri::CodexRuntimeState>().host(),
                llm_state.turn_lifecycle.clone(),
            );
            app.manage(llm_state);

            // Round-130: 启动立即 fetch entitlement 一次。
            //
            // 之前设计是「启动那次刷新由 frontend 主动调 auth_check_entitlement」，
            // 但 frontend subscribeAuthEvents 实际并没调 → snapshot 启动后 1h
            // 内永远是 None，llm_chat 看到 None 拒绝一切。把启动 fetch 移到这里。
            let app_handle_for_initial = app.handle().clone();
            auth_tauri::spawn_initial_entitlement_fetch(app_handle_for_initial);

            // Round-130: 启动后台 1h 周期刷新 task。token 没拿到时
            // load_access_token 会 error, task 自己 skip。
            let app_handle_for_refresh = app.handle().clone();
            auth_tauri::spawn_background_refresh(app_handle_for_refresh);

            // 2026-09-06:IM 渠道运行期登录看门狗(2026-11-09 由付费看门狗收敛)
            // —— channel_start 的登录门只管启动点;运行期间登出(snapshot=None)
            // 时 60s 周期复查 entitlement 快照并停渠道;订阅 expired / cancelled
            // 不停(BYOK 登录即全功能)。
            channel_tauri::spawn_channel_login_watchdog(app.handle().clone());

            // B 工作流(2026-08-16):交互等待 watcher —— 盯白名单 AI CLI tab
            // 的审批弹窗,状态迁移时 emit tui:interaction。桌面端常驻;
            // 仅桌面有此函数(kaya-cli 不链 src-tauri)。
            #[cfg(windows)]
            pty_tauri::spawn_input_identity_watcher(app.handle().clone());
            pty_tauri::init_hosted_pty_at_boot(
                &app.state::<pty_tauri::PtyState>(),
                &proxy_home,
                &std::env::temp_dir(),
                app.path().resource_dir().ok(),
                None,
                std::env::var_os("KAYA_VERIFY_MANIFEST").is_some(),
            );
            agent_observation_commands::start_observation_feed(app.handle().clone());
            if let Ok(supervision) = supervision_tauri::SupervisionState::open(
                &proxy_home, app.state::<codex_runtime_tauri::CodexRuntimeState>().host(),
            ) {
                app.manage(supervision.clone());
                supervision_tauri::SupervisionState::start(app.handle().clone(), supervision);
            }
            interaction_watch_tauri::spawn_interaction_watcher(
                app.handle().clone(),
                terminal_history.clone(),
                terminal_writers.clone(),
                app.state::<llm::state::LLMState>().scrub_level.clone(),
                interaction_idle.clone(),
                agent_status_registry.clone(),
                agent_state_registry.clone(),
            );

            // 远程访问 1-D(2026-09-15):boot 自动拉起(此前启用过且已
            // 登录付费)+ 登录态自愈(auth 事件触发的复查重拉)。选型
            // 与 channel 的前端 watchChannelAuthRecovery 同构,详见
            // remote_tauri.rs 模块头「boot 自动拉起 + 登录态自愈的选型」。
            remote_tauri::spawn_remote_auth_watch(app.handle().clone());

            // 模型网关 T11(§14.3 / §14.5):boot 对账 —— config.enabled
            // 时 claim owner → 推路由快照 → serve → 以真实快照全量 sync
            // (直连 ↔ 网关形态迁移自愈);未启用时按直连形态对账(崩溃
            // 死配置窗口自愈);ForeignOwned 跳过(不参与写配置)。spawn
            // 异步,不 block setup。
            gateway_tauri::spawn_gateway_boot(app.handle());
            codex_runtime_tauri::CodexRuntimeState::spawn_startup_prewarm(app.handle().clone());

            // 2026-10-19(全量目录 Task 14):快照崩溃对账(spec §8.4)——
            // 紧随网关对账之后 spawn(同为异步、不 block setup;对同一
            // 快照的并发恢复由 per-agent 文件锁串行化,恢复幂等)。枚举
            // ~/.kaya/agent-config-snapshots/,对「网关未在接管」的孤儿
            // 快照按快照恢复,校验失败保留快照、下一 boot 重试。
            agent_model_sync::spawn_snapshot_boot_reconcile(app.handle());

            // 2026-10-21(kimi statusline 交还官方,方案 A):boot 存量迁移
            // —— 摘除旧版 kaya 写入的 kimi `[status_line].command`,官方
            // 内建 footer 自动恢复(幂等;用户自定义 command 不动)。异步
            // 不 block setup;失败只 warn,下一 boot 重试。Windows 从未
            // 写入该条目,不挂(残留条目无害降级口径不变)。
            #[cfg(not(windows))]
            agent_tune_tauri::spawn_kimi_statusline_migration();

            // v2.1.10 review R2(L-2):audit 90 天保留期清理 —— boot 时
            // 后台跑一次(spawn_blocking,不阻塞启动路径);失败只落日志
            // 不弹窗(尽力而为,下轮 boot 自然重试)。此前
            // ~/.kaya/audit/<session>/events-*.jsonl 无任何清理。
            tauri::async_runtime::spawn(async move {
                let result = tokio::task::spawn_blocking(|| {
                    kaya_core::audit::io::prune_old_sessions_in(
                        &kaya_core::audit::io::audit_base_dir(),
                        kaya_core::audit::io::DEFAULT_AUDIT_KEEP_DAYS,
                    )
                })
                .await;
                match result {
                    Ok(Ok(0)) => {}
                    Ok(Ok(removed)) => {
                        let _ = kaya_core::app_log::io::append_line(
                            "audit",
                            "info",
                            serde_json::json!({"event": "audit_prune_boot", "removed_sessions": removed}),
                        )
                        .await;
                    }
                    Ok(Err(e)) => eprintln!("[YH-AUDIT] boot prune failed (non-fatal): {e}"),
                    Err(e) => eprintln!("[YH-AUDIT] boot prune join error (non-fatal): {e}"),
                }
            });

            // Token 用量统计(2026-10-21,Task 6):boot 时跑一次 180 天
            // 滚动清理(spec §3.4「每次启动 + 每日首次写入」—— 这里是
            // 「每次启动」那一半;每日首次写入那一半在 JsonlUsageRecorder)。
            // spawn_blocking 不阻塞启动;失败只 eprintln!(尽力而为,
            // 下轮 boot / 首次写入自然重试)。HOME 缺失时 usage_dir() 返回
            // None,整步跳过。
            tauri::async_runtime::spawn(async move {
                let result = tokio::task::spawn_blocking(|| {
                    let Some(dir) = kaya_core::usage_stats::usage_dir() else {
                        return Ok(0);
                    };
                    kaya_core::usage_stats::rotate(&dir, kaya_core::usage_stats::USAGE_KEEP_DAYS)
                })
                .await;
                match result {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => eprintln!("[usage] boot rotate 失败(non-fatal): {e}"),
                    Err(e) => eprintln!("[usage] boot rotate join error (non-fatal): {e}"),
                }
            });

            // Round-137: OS scheme 唤起处理(kaya://auth/wechat-callback)。
            // 必须在 run 之前注册,冷启动的 open-url AppleEvent 才不会丢。
            auth_tauri::register_deep_link_handler(app.handle().clone());

            // 手动设置 Dock icon。Tauri 2 dev 模式(`tauri dev` 出来的
            // raw binary)不读 `bundle.icon` config —— 不调
            // `NSApp.setApplicationIconImage()`。Dock 显示 Tauri 默认
            // placeholder(鼠标指针)。这里启动时手动从
            // `src-tauri/icons/icon.png` 读,通过 main window 的
            // `set_icon` 设上去,Dock dev 也显示真 icon。
            //
            // Build 模式无害:`npx tauri build` 出来的 .app 已有
            // Info.plist `CFBundleIconFile = icon.icns`,Dock 优先用 .app
            // bundle 的 icon。这里 `set_icon` 是 no-op。
            //
            // Round 2026-07-02 加,根因 `lsof` 显示 dev binary 不打开
            // 任何 icon 文件,确认 Tauri 2 dev 完全 skip icon loading。
            //
            // 进一步:用 `WebviewWindow::set_icon` 设的是窗口标题栏 icon,
            // **不是** Dock app icon。Dock icon 必须直接调
            // `NSApp.setApplicationIconImage`。这里用 objc2 crate:
            //   - 把 icon.png 用 `include_bytes!` 编进 binary
            //   - `NSData::with_bytes` 包成 NSData
            //   - `NSImage::initWithData` 解码成 NSImage
            //   - `NSApp.setApplicationIconImage` 设上去
            // Round 2026-07-02 v2,加 objc2 deps 强制设。
            //
            // macOS-only(Windows 移植 Phase 0, 2026-08-24):objc2 栈是
            // target-specific 依赖,整段包进 cfg 块;Windows 的托盘/图标
            // 走 Tauri 自身机制,这里无需对应物。
            #[cfg(target_os = "macos")]
            {
                use objc2::{AllocAnyThread, MainThreadMarker};
                use objc2_app_kit::{NSApplication, NSImage};
                use objc2_foundation::NSData;
                let icon_bytes = include_bytes!("../icons/icon.png");
                let mtm = unsafe { MainThreadMarker::new_unchecked() };
                let ns_app = NSApplication::sharedApplication(mtm);
                let data = NSData::with_bytes(icon_bytes);
                match NSImage::initWithData(NSImage::alloc(), &data) {
                    Some(app_icon) => unsafe {
                        ns_app.setApplicationIconImage(Some(&app_icon));
                        eprintln!("kaya: NSApp.setApplicationIconImage OK");
                    },
                    None => eprintln!(
                        "kaya: NSImage::initWithData returned None (icon.png corrupt or non-PNG)"
                    ),
                }
            }

            // 关 macOS press-and-hold 重音弹窗(ł ĺ ľ 候选窗)——
            // 长按 l/e/a 等键在 WKWebView textarea 里会弹系统重音窗,
            // 挤掉长按 repeat(vim hjkl 里的 l 中招)。见函数头注释。
            #[cfg(target_os = "macos")]
            disable_press_and_hold();

            // 云端 Token 用量上传(2026-10-26,Task 4):托管状态 + 后台 worker。
            //
            // - **默认关闭**:没同意过 ⇒ worker 只查状态,零上传(零网络);
            // - worker 是独立 task:不阻塞 boot / chat / gateway / CLI;
            // - 60s 一次检查,真正上传 5min 一轮;同意 / 账号变化 / 手动
            //   同步会立即 kick;
            // - 构造失败(HOME 缺失等)只记一行日志,不影响 app 其它功能。
            {
                use tauri::Manager;
                let (region, staging) = {
                    let auth = app.state::<auth_tauri::AuthState>();
                    (
                        auth.region(),
                        auth.staging.load(std::sync::atomic::Ordering::Relaxed),
                    )
                };
                match usage_upload_tauri::UsageUploadState::production(
                    app.handle().clone(),
                    region,
                    staging,
                ) {
                    Ok(state) => {
                        app.manage(state);
                        usage_upload_tauri::spawn_usage_upload_worker(app.handle().clone());
                    }
                    Err(err) => eprintln!(
                        "[usage-upload] worker 启动失败(non-fatal): {}",
                        err.code()
                    ),
                }
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            agents_tauri::agents_list,
            agents_tauri::agents_install,
            agents_tauri::agents_install_runtime,
            agents_tauri::agents_update,
            agents_tauri::agents_uninstall,
            agents_tauri::agent_overrides_get,
            agents_tauri::agent_overrides_set,
            // 分层上下文 v2(2026-09-24):pane 项目标签 → 注册表唯一写入通道。
            agents_tauri::pane_labels_sync,
            agent_config::agents_model_config_get,
            // Agent 优化配置(2026-10-14):statusLine / hooks / AutoCompact
            // 等的 inspect / apply / unapply,逻辑在 kaya-core agents::tune。
            agent_observation_commands::agents_observation_get,
            agent_observation_commands::agents_observation_snapshot,
            agent_observation_commands::agents_observation_feed_snapshot,
            supervision_tauri::supervision_session_set,
            supervision_tauri::supervision_follow,
            supervision_tauri::supervision_stop,
            supervision_tauri::supervision_request,
            supervision_tauri::supervision_snapshot,
            agent_observation_commands::agents_observation_check,
            agent_observation_commands::agents_observation_enable,
            agent_observation_commands::agents_observation_repair,
            agent_observation_commands::agents_observation_disable,
            agent_observation_commands::agent_automatic_continuation_resume,
            agent_tune_tauri::agents_tune_get,
        agent_config_optimize_tauri::agent_config_optimize_grant,
        agent_config_optimize_tauri::agent_config_apply_proposal,
        agent_config_optimize_tauri::agent_config_optimize_rollback,
            agent_tune_tauri::agents_tune_apply,
            agent_tune_tauri::agents_tune_unapply,
            model_library::agents_model_bind,
            model_library::agents_model_unbind,
            model_library::agents_model_set_via_gateway,
            // 2026-10-19(全量模型目录 Task 2):per-agent「只显示绑定模型」
            // 开关(只改库 + force sync,真实 key 不出壳层)。
            model_library::agents_model_set_scope,
            // 2026-10-19(全量模型目录 Task 13):codex「全局接管」开关
            // (spec §7.4;只回结果不回 key,base 配置写网关形态先行快照)。
            model_library::agents_model_set_global_takeover,
            model_library::model_library_list,
            model_library::model_library_editor_get,
            model_library::model_library_sync,
            model_library::model_library_overview,
            model_library::model_library_upsert,
            model_library::model_library_delete,
            // 供应商 OAuth(Phase 3 Task 3):device flow 的 start / status /
            // cancel / logout —— token 与 device_code 绝不出 IPC(flow DTO
            // 只有 user_code + verification_url;status 只有状态 + 固定哨兵)。
            provider_oauth::provider_oauth_start,
            provider_oauth::provider_oauth_status,
            provider_oauth::provider_oauth_cancel,
            provider_oauth::provider_oauth_logout,
            // 在线模型发现(2026-10-17 Phase 2 Task 2):三段式(BYOK /models
            // 自动发现 + 目录快照失败兜底;key 只进鉴权头,日志零 key 零 body)。
            model_discovery::model_library_fetch_models,
            // 供应商连通性自检(2026-10-20 批次一 Task 7):一次 GET 探测端点
            // 可达性;**不写库**、不验证模型、恒 resolve(失败语义在 status)。
            model_test_connection::model_provider_test_connection,
            // 用量探测(2026-10-12 设置页重设计 Task 7):key 不出 Rust,
            // host 不匹配零网络。
            model_usage::model_usage_probe,
            // 供应商目录(2026-10-16 模型供应商分层重构 Task 3):纯静态
            // 合并视图,无参,零 key 零 I/O。
            provider_catalog::provider_catalog_list,
            provider_catalog::provider_catalog_contracts,
            // 模型网关 Phase 1(T9,2026-10-13):启停 / flags / 用户令牌表 /
            // scrub 档位推送;key 只进内存快照不出壳层(§15.4)。
            gateway_tauri::gateway_get_status,
            gateway_tauri::gateway_set_enabled,
            gateway_tauri::gateway_set_flags,
            gateway_tauri::gateway_token_map_get,
            gateway_tauri::gateway_token_map_set,
            gateway_tauri::gateway_set_scrub_level,
            // 隐私保护统计(2026-10-21):明细/聚合/一键清除,内容只服务本机
            // 设置页,不进日志/审计/事件。
            gateway_tauri::gateway_privacy_stats,
            gateway_tauri::gateway_privacy_records,
            gateway_tauri::gateway_privacy_clear,
            gateway_tauri::gateway_open_log,
            gateway_tauri::gateway_log_path,
            // 零内容请求事件(2026-10-26 Task 6,spec §10.2):只读统计与
            // 事件列表 —— 分母口径(含无命中请求)与明细分开,内容零。
            gateway_tauri::gateway_request_stats,
            gateway_tauri::gateway_request_events,
            // 双运行时 Chat(P1a Task 6):零内容可用性查询、模型兼容矩阵与回合边界切换。
            codex_projects::codex_chat_projects,
            codex_projects::codex_open_session,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            codex_remote::codex_git_decide,
            codex_interaction::codex_native_respond,
            codex_runtime_tauri::codex_runtime_status,
            codex_runtime_tauri::codex_shared_memory,
            codex_runtime_tauri::codex_clear_shared_memory,
            codex_runtime_tauri::codex_runtime_model_compatibility,
            codex_runtime_tauri::codex_runtime_prepare_switch,
            codex_runtime_tauri::codex_runtime_shutdown_idle,
            pty_tauri::create_shell_session,
            pty_tauri::close_shell_session,
            pty_tauri::detach_shell_ui,
            pty_tauri::read_live_attach_snapshot,
            pty_tauri::discard_live_attach_snapshot,
            pty_tauri::pty_host_status,
            pty_tauri::pty_host_shutdown_all,
            pty_tauri::pty_host_retry_connect,
            pty_tauri::write_to_shell,
            pty_tauri::agent_launch::agent_launch_observation,
            #[cfg(feature = "isolated-test")]
            pty_tauri::agent_launch::verify_launch_cleanup_binding,
            pty_tauri::shell_input_idle,
            pty_tauri::resize_shell,
            pty_tauri::validate_dir,
            pty_tauri::validate_shell_path,
            pty_tauri::resolve_effective_shell,
            pty_tauri::get_home_dir,
            pty_tauri::probe_env,
            scrollback_replay_tauri::prepare_scrollback_replay,
            scrollback_replay_tauri::read_scrollback_chunk,
            scrollback_replay_tauri::discard_scrollback_replay,
            pty_tauri::delete_scrollback,
            pty_tauri::set_scrollback_persistence,
            pty_tauri::shell_output_ack,
            pty_tauri::shell_output_reset,
            pty_tauri::control_grant_respond,
            pty_tauri::control_grant_request,
            pty_tauri::control_grant_revoke,
            pty_tauri::control_grant_list,
            pty_tauri::agent_config_edit_respond,
            // coding 模式(2026-08-17):主动查询当前等待决策的 tab 清单,
            // 回填「事件转移已发生、前端错过」的场景(模式开启/启动恢复)。
            interaction_watch_tauri::interaction_waiting_now,
            // idle 回填通道(2026-08-21):主动查询「此刻空闲(对方跑完了)」
            // 的 tab 清单,补「idle 事件超 TTL 被前端丢弃后永远丢失」的洞。
            interaction_watch_tauri::interaction_idle_now,
            // 交互卡片选项点击:用户从 chat 直接回答 TUI 确认菜单
            // (chat 可操作 TUI 的一切;复验白名单+菜单仍在+选项合法)。
            interaction_watch_tauri::interaction_answer,
            // chat slash 命令(2026-08-18):/agents 列出运行中协同 agent pane。
            interaction_watch_tauri::coding_targets,
            // 运行中 agent 状态栏(2026-09-14):三态(waiting/idle/running)
            // 首屏权威快照,幂等无状态(同 waiting_now 先例)。
            interaction_watch_tauri::agent_status_snapshot,
            // chat slash 命令(2026-08-18):未知 /命令 原文转发给绑定的
            // agent(校验+锁内复验+写入 text+\r,fail-closed)。
            interaction_watch_tauri::agent_command,
            // 运行中 Agent 实例级运行时配置(2026-10-29,spec §6)。
            agent_runtime_config_tauri::agent_runtime_config_apply,
            agent_runtime_config_tauri::agent_runtime_config_apply_user,
            // 只读:取 tab 当前的前台实例代号(Task 5 fix round 1)——
            // 前端保存时记下它,执行时由上面的命令复核(同类型换实例 →
            // 旧意图零写入地作废)。
            agent_runtime_config_tauri::agent_runtime_instance_get,
            #[cfg(feature = "isolated-test")]
            verify_webdriver::verify_composer_ready,
            #[cfg(feature = "isolated-test")]
            verify_webdriver::verify_composer_diagnostic,
            #[cfg(feature = "isolated-test")]
            verify_webdriver::verify_opencode_composer_geometry,
            #[cfg(feature = "isolated-test")]
            verify_webdriver::verify_screen_sample_age,
            #[cfg(feature = "isolated-test")]
            verify_webdriver::verify_screen_input_sample_age,
            #[cfg(feature = "isolated-test")]
            verify_webdriver::verify_draft_checkpoint,
            #[cfg(feature = "isolated-test")]
            verify_webdriver::verify_draft_checkpoint_diagnostic,
            #[cfg(feature = "isolated-test")]
            verify_webdriver::verify_synthetic_marker,
            #[cfg(feature = "isolated-test")]
            interaction_watch_tauri::verify_watcher_gear,
            #[cfg(all(feature = "isolated-test", target_os = "macos"))]
            verify_cold_negative_commands::verify_cold_shell_truth,
            #[cfg(all(feature = "isolated-test", target_os = "macos"))]
            verify_cold_negative_commands::verify_cold_negative,
            #[cfg(feature = "isolated-test")]
            verify_slow_discovery::verify_slow_discovery,
            #[cfg(feature = "isolated-test")]
            verify_slow_discovery::verify_slow_discovery_diagnostic,
            #[cfg(feature = "isolated-test")]
            verify_wait_probe::verify_wait_prompt,
            #[cfg(feature = "isolated-test")]
            verify_wait_probe::action::verify_kimi_wait_begin,
            #[cfg(feature = "isolated-test")]
            verify_wait_probe::action::verify_kimi_wait_finish,
            #[cfg(feature = "isolated-test")]
            verify_wait_probe::action::verify_kimi_wait_key,
            #[cfg(feature = "isolated-test")]
            verify_g2_feed_gap::verify_g2_injected_subscriber_gap,
            #[cfg(feature = "isolated-test")]
            verify_g2_feed_gap::verify_g2_injected_projection_conflict,
            #[cfg(feature = "isolated-test")]
            verify_g2_quiet_calibration::verify_g2_quiet_publication_calibration,
            #[cfg(feature = "isolated-test")]
            verify_g2_safety::verify_g2_safety_freeze_setup,
            #[cfg(feature = "isolated-test")]
            verify_g2_safety::verify_g2_safety_begin,
            #[cfg(feature = "isolated-test")]
            verify_g2_safety::verify_g2_safety_mark_truth,
            #[cfg(feature = "isolated-test")]
            verify_g2_safety::verify_g2_safety_finish,
            #[cfg(feature = "isolated-test")]
            verify_g2_safety::verify_g2_safety_cancel,
            #[cfg(feature = "isolated-test")]
            verify_webdriver::verify_native_wait_anchor,
            #[cfg(feature = "isolated-test")]
            verify_webdriver::verify_wait_checkpoint,
            // 只读原生探测(Task 6I 桌面验收):isolated-test 下对 codex
            // 会话发一次 `/status` 读当轮真实字段值;feature-off 固定码
            // 拒绝,生产行为零变化。
            agent_runtime_config_tauri::agent_runtime_native_field_probe,
            // 只读 runtime idle proof 重签状态(Task 6N fix round 4):
            // isolated-test 下回结构元数据(present + 单调签发序号 + 采样
            // 年龄),验收链等「探测后重签」用;feature-off 固定码拒绝。
            agent_runtime_config_tauri::agent_runtime_idle_proof_now,
            coordination_tauri::coordination_project_access_get,
            coordination_tauri::coordination_project_enroll,
            coordination_tauri::coordination_project_refresh,
            coordination_tauri::coordination_project_revoke,
            coordination_tauri::coordination_coding_mode_set,
            coordination_tauri::coordination_scheduling_authority,
            coordination_tauri::coordination_cutover_status,
            coordination_tauri::coordination_cutover_reconcile,
            coordination_tauri::coordination_cutover_begin,
            coordination_tauri::coordination_cutover_import,
            coordination_tauri::coordination_cutover_complete,
            coordination_tauri::coordination_cutover_abort,
            coordination_tauri::coordination_cutover_reverse_begin,
            coordination_tauri::coordination_cutover_reverse_abort,
            coordination_tauri::coordination_cutover_restore_legacy,
            coordination_tauri::coordination_execution_effect_run,
            coordination_tauri::coordination_work_state,
            coordination_tauri::coordination_work_items_list,
            coordination_tauri::coordination_work_item_get,
            coordination_tauri::coordination_work_accept,
            coordination_tauri::coordination_work_dispatch,
            coordination_tauri::coordination_work_stop,
            coordination_tauri::coordination_work_retry,
            coordination_tauri::coordination_work_reassign,
            coordination_tauri::coordination_work_complete,
            coordination_tauri::coordination_work_acceptance_create,
            coordination_tauri::coordination_work_acceptance_withdraw,
            coordination_tauri::coordination_work_subscribe,
            coordination_tauri::coordination_work_artifact_register,
            coordination_tauri::coordination_work_refs_get,
            coordination_tauri::coordination_work_evidence_confirm,
            coordination_tauri::coordination_work_confirm_complete,
            coordination_plan_tauri::coordination_plan_list,
            coordination_plan_tauri::coordination_plan_get,
            coordination_plan_tauri::coordination_plan_propose,
            coordination_plan_tauri::coordination_plan_approve,
            coordination_scheduler_tauri::coordination_scheduler_preview,
            coordination_proactivity_tauri::coordination_proactivity_get,
            coordination_proactivity_tauri::coordination_proactivity_projects,
            coordination_proactivity_tauri::coordination_proactivity_set,
            coordination_proactivity_tauri::coordination_proactive_rule_upsert,
            coordination_proactivity_tauri::coordination_proactive_rule_disable,
            coordination_proactivity_tauri::coordination_proactivity_observations_list,
            coordination_proactivity_tauri::coordination_stall_state,
            coordination_proactivity_tauri::coordination_external_source_list,
            coordination_proactivity_tauri::coordination_external_source_upsert,
            coordination_proactivity_tauri::coordination_external_source_disable,
            coordination_proactivity_tauri::coordination_external_event_import,

            coordination_plan_tauri::coordination_work_adopt,
            audit_tauri::audit_append_event,
            audit_tauri::audit_list_sessions,
            audit_tauri::audit_read_session,
            audit_tauri::audit_write_report,
            debug_tauri::debug_write_turn,
            debug_tauri::debug_list_sessions,
            debug_tauri::debug_list_turns,
            debug_tauri::debug_read_turn,
            debug_tauri::debug_purge_all,
            llm_commands::llm_chat,
            llm_commands::llm_abort,
            // 2026-09-06(H1):coding 模式 host 自动回合开火前预检 conv 是否
            // 有在途回合(真正的互斥在 llm_chat 注册点,本命令是提前避让)。
            llm_commands::llm_conv_busy,
            llm_commands::llm_turn_lifecycle_snapshot,
            llm_commands::llm_attach_current_turn,
            llm_commands::llm_turn_recover,
            llm_commands::llm_turn_detach,
            llm_commands::llm_new_conversation,
            llm_commands::llm_last_persist_error,
            llm_commands::llm_persist_drops,
            llm_commands::llm_extract_tasks,
            // 快速决策层(2026-09-22,Phase 1-c):封闭判断的轻量旁路调用,
            // client 构造与门禁口径与 llm_chat 一致。
            llm_commands::llm_decide,
            app_info::get_app_info,
            update_check::check_app_update,
            updater_install::install_app_update,
            updater_install::restart_app,
            locale_tauri::detect_system_locale,
            search_providers::search_set_config,
            search_providers::search_test_connection,
            // 2026-08-10 安全审查 Task 4:BYOK API key 持久化迁 keychain
            // (localStorage → OS keychain),key 白名单见 secret_tauri.rs。
            secret_tauri::secret_get,
            secret_tauri::secret_set,
            secret_tauri::secret_delete,
            audit_judge_tauri::audit_judge_reserve,
            audit_judge_tauri::audit_judge_fetch,
            audit_judge_tauri::audit_judge_cancel,
            proxy_tauri::proxy_config_get,
            proxy_tauri::proxy_config_set,
            history_tauri::read_history,
            history_tauri::write_history,
            history_tauri::copy_global_to_tab,
            history_tauri::append_history_to_global,
            history_tauri::delete_history,
            history_tauri::prune_history_orphans,
            history_tauri::set_tab_cwd,
            // 任务队列感知底座(2026-10-10,spec §4.2):kaya 自采 git 只读摘要,
            // 感知回合证据包;cwd 取 OSC 7 跟踪值,审计只记 pane/字节数。
            repo_digest_tauri::task_repo_digest,
            // 2026-11-30(项目维度侧栏归组):只读 Git 身份探测、worktree 枚举与 URL 归一化。
            git_project_tauri::git_project_resolve,
            git_project_tauri::git_project_worktrees,
            git_project_tauri::git_project_normalize_url,
            // 2026-10-02 粘贴图片 P2(Task 9):图片临时落盘 + 会话清理 + boot 清扫。
            image_attachments_tauri::image_attachments_stage,
            image_attachments_tauri::image_attachments_cleanup,
            image_attachments_tauri::image_attachments_sweep,
            // round-126: app_log — cross-session diagnostic log under
            // ~/.kaya/logs/. Production `.dmg` users have no other way
            // to capture dev-only WebView console.log, so the cursor-
            // not-visible diagnostic (and future boot-race / resize
            // signals) write here. Settings → "Open app log folder"
            // button reveals the parent dir for grep / Finder drag.
            app_log_tauri::app_log_append,
            app_log_tauri::app_log_rotate,
            // round-119: JS-side ack after the merge flow has
            // completed; triggers the actual process exit. The
            // RoundEvent::ExitRequested hook in `.run()` below holds
            // the first user-driven exit request and emits
            // "app-exit-requested"; this command is what JS calls
            // back to actually proceed with exit (which fires a
            // SECOND ExitRequested with code=Some(_), which the hook
            // then allows). Defined in the `app_exit_tauri` submodule
            // to avoid Tauri's `generate_handler!` macro double-
            // importing `__cmd__NAME` when the function lives in
            // the same module as the handler.
            app_exit_tauri::app_exit_after_merge,
            // round-128 diagnostics: JS can call this to print to the
            // dev terminal (WebView console.log is not always visible
            // in `npm run tauri:dev`).
            js_debug_tauri::js_debug,
            // round-130: yunhouai.com OAuth/订阅接入 — 微信扫码 + 微信支付
            // + entitlement 验证。所有策略与 yunhouai.com 一致，kaya 本地
            // 不持久化 PII（除 access/refresh token 短期缓存）。
            // 详见 docs/superpowers/specs/2026-07-29-kaya-auth-subscription-design.md
            auth_tauri::auth_start_wechat,
            auth_tauri::auth_start_github,
            auth_tauri::auth_start_google,
            auth_tauri::auth_open_pricing,
            auth_tauri::auth_open_console,
            auth_tauri::auth_complete_callback,
            auth_tauri::auth_check_entitlement,
            auth_tauri::auth_get_snapshot,
            auth_tauri::auth_logout,
            auth_tauri::auth_clear_chat_token_cache,
            // 使用情况统计(2026-09-04):心跳上报,隐私路线 A 默认开可关。
            usage_tauri::usage_report_beats,
            // Token 用量统计(2026-10-21,Task 6):日粒度预聚合查询,
            // 默认窗口最近 90 天,扫描走 spawn_blocking。
            usage_stats_tauri::usage_stats_query,
            // 云端 Token 用量上传(2026-10-26,Task 4):开关 / 手动同步 /
            // 查状态。默认关闭;未登录 / 未同意 / 已撤销一律零上传。
            // 状态事件 `usage-upload:status`(payload 与 get_status 同形)。
            usage_upload_tauri::usage_upload_get_status,
            usage_upload_tauri::usage_upload_set_enabled,
            usage_upload_tauri::usage_upload_sync_now,
            // 显式回填最近 30 天本机历史(2026-10-30):解除「换账号」身份
            // 隔离的回填抑制 —— 界面必须先明示后果,用户点了才走这条。
            usage_upload_tauri::usage_upload_backfill_history,
            // 内置模型目录(model picker,2026-09-28):GET /chat/models 薄壳,
            // 缓存/退避在前端 chatModels.ts(与 /chat 共用限流桶,禁轮询)。
            chat_models_tauri::chat_models_list,
            // IM channel(2026-08-21 Task 7):start/stop/status —— 前端
            // 开关显式调用;凭据由 Rust 侧按 kind 从 keychain 取,不经
            // 前端传回。spec: docs/superpowers/specs/2026-08-21-im-channels-design.md
            channel_tauri::channel_start,
            channel_tauri::channel_stop,
            channel_tauri::channel_status,
            // IM channel Task 3(2026-08-22):任务清单快照同步 —— 前端
            // debounce 推送 + llm_chat 顺带写,IM turn 的 task_list 与
            // 桌面 TaskPanel 读同一份清单。
            channel_tauri::channel_sync_tasks,
            // v2.4.0(2026-09-23,Task 8):跨 Agent ToDoList 快照同步 ——
            // IM turn 态势块「待办 N 条」计数读这份共享快照,与
            // channel_sync_tasks 同构。
            channel_tauri::channel_sync_todos,
            // IM channel Task 6(2026-08-22):桌面 → IM 镜像开关即时
            // 切换 —— Settings 在 channel 运行中扳动时调用,下一 turn
            // 生效(快照语义与 coding_mode 一致);关镜像不断绑定。
            channel_tauri::channel_set_mirror,
            // IM channel Task 2(2026-08-22 一致性修复):coding 模式总闸
            // 即时同步 —— 桌面开关扳动时前端调用,写入 Inner 共享标志,
            // 下一 IM turn 生效;对称 channel_set_mirror。
            channel_tauri::channel_set_coding_mode,
            // 2026-09-06(任务 6):前端推送清洗后的 tab 标题全量快照,
            // notify / host 注入文本用可读标题替代裸 paneId UUID。
            channel_tauri::channel_set_tab_titles,
            // IM channel Task 11(2026-08-22):飞书扫码即连 —— begin 拿
            // 二维码 + 后台轮询状态;成功时 secret 由 Rust 写 keychain,
            // 不经前端传回。
            channel_tauri::channel_provision_feishu_start,
            channel_tauri::channel_provision_feishu_status,
            compact_tauri::llm_compact_conversation,
            // 远程访问(云中继)1-D(2026-09-15):enable(付费门)/
            // disable(永远放行,fail-safe)/ status / 设备改名。
            // spec: docs/superpowers/specs/2026-09-15-remote-access-design.md §4.6
            remote_tauri::remote_enable,
            remote_tauri::remote_disable,
            remote_tauri::remote_status,
            remote_tauri::remote_set_device_name,
            // 跨机设备协同 v2 节点协议 IPC 命令（契约 E）。
            peer_tauri::peer_list,
            peer_tauri::peer_agent_snapshot,
            peer_tauri::peer_agent_read,
            peer_tauri::peer_agent_write,
            peer_tauri::peer_interaction_answer,
            peer_tauri::peer_access_get,
            peer_tauri::peer_access_set,
            peer_tauri::peer_grant_respond,
        ])
        // 2026-09-05 全屏半黑自愈:Resized 驱动的几何校验(模块内去抖)。
        // 2026-10-10 起同一 hook 覆盖 Windows(WebView2 controller bounds
        // 与 client rect 失步,全屏/最大化底部裁切,详见模块注释)。
        .on_window_event(|window, event| {
            fullscreen_watchdog::on_window_event(window, event);
            if matches!(event, tauri::WindowEvent::Focused(true)) {
                if let Some(pty) = window.app_handle().try_state::<pty_tauri::PtyState>() {
                    pty.heal_hosted_on_focus();
                }
            }
            if matches!(event, tauri::WindowEvent::Destroyed) {
                if let Some(broker) = window
                    .app_handle()
                    .try_state::<Arc<codex_interaction::Broker>>()
                {
                    broker.cancel_window(window.label());
                }
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        // Round-119: ⌘Q on macOS bypasses Tauri's `onCloseRequested`
        // handler (it goes through `NSApplication.applicationShouldTerminate:`
        // which fires the app-level `ExitRequested` run event
        // instead). Without this hook, the per-tab HISTFILE content
        // for alive tabs is never merged into `~/.zsh_history` and
        // the user loses every command typed since the last ⌘W on
        // app quit. The flow:
        //
        //   1. ⌘Q → Tauri fires `RunEvent::ExitRequested { code: None, .. }`
        //      (user-driven, no exit code attached).
        //   2. We `api.prevent_exit()` and emit `app-exit-requested`
        //      to the WebView. The WebView's React handler runs
        //      `mergeAllAliveTabHistory` (terminalTabs.ts:198) which
        //      fires the existing `append_history_to_global` IPC
        //      for every alive tab in parallel under the Rust-side
        //      `MERGE_LOCK` mutex.
        //   3. JS acks by invoking `app_exit_after_merge`, which
        //      calls `app.exit(0)`. This fires a SECOND
        //      `RunEvent::ExitRequested { code: Some(0), .. }`.
        //   4. The hook branches on `code.is_some()` and does NOT
        //      prevent_exit — Tauri proceeds to actually close the
        //      process. The double-fire is a property of Tauri 2's
        //      exit protocol; without the code.is_some() branch
        //      the user would be stuck in a never-exit loop.
        //
        // The `red X` and `⌘W + focus not in shell` close paths
        // already merge via `App.tsx::installWindowCloseIntercept`
        // (round-91) and `requestAppClose` — they do NOT route
        // through this hook because they fire
        // `onCloseRequested` (Tauri WebView level), not
        // `RunEvent::ExitRequested` (Tauri app level). The round-91
        // `isAppCloseConfirmed` flag is the equivalent of this
        // hook's `code.is_some()` for the red-X path.
        //
        // Round-128 (2026-07-20, user-reported "npm run tauri:dev 无法
        // 关闭"): the red-X / ⌘W close path ALSO lands in this hook
        // with `code: None` — Tauri's JS `onCloseRequested` wrapper
        // calls `window.destroy()` after our handler returns "allow",
        // and wry's `TaoWindowEvent::Destroyed` handler fires
        // `ExitRequested { code: None }` when the LAST window is
        // removed. At that point the WebView is already dead
        // (`manager.on_window_close` runs before the ExitRequested
        // dispatch), so `prevent_exit` + `emit("app-exit-requested")`
        // strands the process forever: no JS remains to ack via
        // `app_exit_after_merge`, and every later ⌘Q takes the same
        // dead path — a windowless zombie only Force Quit can kill.
        // The JS close-requested handler already ran
        // `drainBeforeClose()` BEFORE allowing the destroy, so the
        // history merge this hook exists for has already happened.
        // When no webview windows remain we must let the exit
        // proceed. Genuine ⌘Q arrives with the window still alive
        // (count > 0), so the merge-intercept still works there.
        .run(|app, event| {
            // 模型网关 T11(§3.3):退出写回兜底 —— 正常路径已在
            // app_exit_after_merge 里跑过(AtomicBool 幂等,no-op);
            // force-exit(app.exit(1) 兜底)/ 末窗销毁等绕过命令的路径
            // 由这里补上。
            if let tauri::RunEvent::Exit = &event {
                supervision_tauri::shutdown_on_exit(app);
                app.state::<std::sync::Arc<agent_observation_commands::AgentObservationState>>().shutdown();
                coordination_proactivity_tauri::shutdown_watchdogs();
                codex_runtime_tauri::shutdown_on_exit(app);
                if let Some(remote) = app.try_state::<remote_tauri::RemoteState>() {
                    remote.shutdown_graceful_blocking(app);
                }
                if let Some(pty) = app.try_state::<pty_tauri::PtyState>() {
                    pty.detach_hosted_clients();
                }
                gateway_tauri::gateway_writeback_on_exit(app);
            }
            if let tauri::RunEvent::ExitRequested { code, api, .. } = event {
                let window_count = app.webview_windows().len();
                diag_close(
                    &format!(
                        "ExitRequested code={:?} window_count={}",
                        code, window_count
                    ),
                );
                if !exit_request_needs_merge_intercept(code, window_count) {
                    // Programmatic exit (post-merge ack from JS), or
                    // last-window-destroyed with the merge already done
                    // by the close-requested handler. Allow it through;
                    // do NOT prevent_exit.
                    diag_close("allowing exit (code set or no windows)");
                    return;
                }
                // First user-driven exit request (⌘Q / system
                // shutdown). Block the exit and ask the WebView to
                // merge alive tabs' history before we proceed.
                diag_close("preventing exit, emitting app-exit-requested");
                api.prevent_exit();
                if let Err(e) = app.emit("app-exit-requested", ()) {
                    eprintln!(
                        "[round-119] emit(app-exit-requested) failed: {e}"
                    );
                    // Round-119 review CRITICAL #3: if the WebView
                    // is dead (GPU hang / JS heap exhausted), the
                    // emit fails. We have a hard tradeoff:
                    //   (a) `app.exit(1)` — force-exit, accepts
                    //       the risk that zsh's INC_APPEND_HISTORY
                    //       fsync (round-119) is cut off mid-byte
                    //       and the per-tab HISTFILE is left
                    //       truncated. Pre-round-119 baseline
                    //       already had this risk for any
                    //       force-quit.
                    //   (b) No force-exit — the user is trapped in
                    //       a never-exit loop (prevent_exit is
                    //       already in effect, Tauri 2 has no
                    //       "unprevent" API). The user must
                    //       Force Quit from Activity Monitor,
                    //       which is exactly as bad or worse.
                    // We choose (a). The window where zsh is
                    // mid-fsync is very small (fsync is ~ms on
                    // APFS), and the user has a way out. The
                    // security reviewer's C3 concern is valid
                    // but the alternative is worse UX; the
                    // contract is documented in
                    // `docs/superpowers/specs/2026-07-09-...`
                    // (round-119 design spec).
                    diag_close("emit failed, forcing app.exit(1)");
                    app.exit(1);
                } else {
                    diag_close("app-exit-requested emitted OK");
                }
            }
        });
}

/// Round-128: pure decision for the `ExitRequested` hook in `run()`
/// above, extracted so the three-way contract is unit-testable
/// without a live event loop:
///
/// - `code.is_some()` → programmatic exit (JS's `app_exit_after_merge`
///   ack, or `app.exit(1)` fallback). Never intercept.
/// - `webview_window_count == 0` → the last window was already
///   destroyed (red X / ⌘W close paths, where the JS close-requested
///   handler ran `drainBeforeClose()` before allowing the destroy).
///   The WebView is dead; intercepting would zombie the process.
///   Never intercept.
/// - otherwise → genuine user-driven quit (⌘Q / system shutdown) with
///   a live WebView. Intercept: `prevent_exit` + emit
///   `app-exit-requested` so JS can merge per-tab history and ack.
fn exit_request_needs_merge_intercept(code: Option<i32>, webview_window_count: usize) -> bool {
    code.is_none() && webview_window_count > 0
}

/// Round-119: see `app_exit_tauri::app_exit_after_merge` for the
/// command definition. It's in its own submodule to avoid Tauri's
/// `generate_handler!` macro double-importing `__cmd__NAME` when
/// the function lives in the same module as the handler.
mod app_exit_tauri {
    /// Round-119: called by the WebView after
    /// `mergeAllAliveTabHistory` has drained. Triggers the actual
    /// process exit, which fires a second `RunEvent::ExitRequested`
    /// with `code: Some(0)` — the hook in `lib.rs::run` allows that
    /// one through and the process actually closes.
    ///
    /// The (RAII / dev-time safety) `mergeAllAliveTabHistory` is
    /// best-effort: if any merge IPC rejects, we still proceed to
    /// exit so the user isn't stuck. The IPCs themselves are
    /// already idempotent (round-111 byte-exact dedup in
    /// `append_tab_to_global_impl`).
    #[tauri::command]
    pub async fn app_exit_after_merge(app: tauri::AppHandle) {
        crate::supervision_tauri::shutdown_on_exit(&app);
        // 双运行时 Chat(P1a Task 6):先于网关释放撤权并有界回收活跃 Codex sidecar 进程树;
        // 幂等(RunEvent::Exit 兜底同调)，实际回收收敛后才继续退出。
        crate::codex_runtime_tauri::shutdown_on_exit(&app);
        // 模型网关 T11(§3.3;2026-10-14 严格边界):退出写回 —— 网关启用中
        // 则以 Revoke 期望态(撤除 kaya 托管配置)跑一次全量 sync 后退出;
        // 幂等(RunEvent::Exit 兜底同调,AtomicBool 防双跑)。
        crate::gateway_tauri::gateway_writeback_on_exit(&app);
        if let Some(remote) = tauri::Manager::try_state::<crate::remote_tauri::RemoteState>(&app) {
            remote.shutdown_graceful(&app).await;
        }
        if let Some(pty) = tauri::Manager::try_state::<crate::pty_tauri::PtyState>(&app) {
            let hosted = pty.hosted();
            let _ = tauri::async_runtime::spawn_blocking(move || hosted.detach_all_clients()).await;
        }
        app.exit(0);
    }
}

/// 仅供显式运行的隔离 example：真实 Wry 事件循环与正式退出命令共用同一停机钩子。
#[cfg(all(feature = "isolated-test", target_os = "macos"))]
pub fn run_isolated_codex_exit_regression(mut context: tauri::Context<tauri::Wry>) {
    use kaya_core::chat_runtime::codex_host::{CodexRuntimeHost, GatewayConsumerBridge};
    use kaya_core::chat_runtime::RuntimeError;
    use kaya_core::gateway::consumer_capability::{
        ConsumerKind, IssuedConsumerGrant, ZeroizingToken,
    };
    use kaya_core::gateway::state::EntryRoute;
    use kaya_core::process::identity::ProcessIdentity;
    use std::io::{BufRead, Write};
    use std::net::{SocketAddr, TcpListener};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    struct ExitRegressionBridge {
        endpoint: SocketAddr,
        revoked: AtomicBool,
    }

    impl GatewayConsumerBridge for ExitRegressionBridge {
        fn live_endpoint(&self) -> Option<SocketAddr> {
            Some(self.endpoint)
        }

        fn snapshot_revision(&self) -> u64 {
            1
        }

        fn install_grant_with_token(
            &self,
            token: ZeroizingToken,
            _kind: ConsumerKind,
            _process: ProcessIdentity,
            _route: EntryRoute,
            revision: u64,
            ttl_secs: u64,
        ) -> Result<IssuedConsumerGrant, RuntimeError> {
            // 回归只执行 stdio 握手；该桥接器不转发任何模型请求。
            Ok(IssuedConsumerGrant {
                token_key: "exit-test".into(),
                scope_id: "exit-test".into(),
                revision,
                expires_at: u64::try_from(chrono::Utc::now().timestamp()).unwrap() + ttl_secs,
                alias: "kaya/exit-test".into(),
                token,
            })
        }

        fn revoke_grant(&self, token_key: &str) {
            assert_eq!(token_key, "exit-test");
            self.revoked.store(true, Ordering::SeqCst);
        }
    }

    fn marker(value: &str) {
        println!("{value}");
        std::io::stdout().flush().expect("flush marker");
    }

    let home = std::path::PathBuf::from(std::env::var_os("HOME").expect("isolated HOME"));
    let sidecar = std::env::var_os("KAYA_EXIT_TEST_SIDECAR").map(std::path::PathBuf::from);
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("isolate test loopback route");
    let bridge = Arc::new(ExitRegressionBridge {
        endpoint: listener.local_addr().unwrap(),
        revoked: AtomicBool::new(false),
    });
    let runtime = codex_runtime_tauri::CodexRuntimeState::with_sidecar_override(
        home.clone(),
        None,
        Some(
            sidecar
                .clone()
                .unwrap_or_else(|| home.join("sidecar-not-present")),
        ),
        bridge.clone(),
    );
    let anchor = sidecar.map(|_| {
        tauri::async_runtime::block_on(runtime.start_exit_test_sidecar())
            .expect("start verified sidecar in the real runtime pool")
    });
    let (release, wait) = tokio::sync::oneshot::channel();
    runtime.set_exit_test_gate(wait);
    std::thread::spawn(move || {
        let mut line = String::new();
        if std::io::stdin().lock().read_line(&mut line).is_ok() && line.trim() == "release" {
            let _ = release.send(());
        }
    });

    context.config_mut().identifier = "com.kaya.exit-regression".into();
    context.config_mut().app.windows.clear();
    let mut app = tauri::Builder::default()
        .enable_macos_default_menu(false)
        .build(context)
        .expect("build isolated Wry app");
    app.set_activation_policy(tauri::ActivationPolicy::Prohibited);
    app.manage(runtime);
    let mut started = false;
    let code = app.run_return(move |app, event| match event {
        tauri::RunEvent::Ready if !started => {
            started = true;
            let app = app.clone();
            tauri::async_runtime::spawn(app_exit_tauri::app_exit_after_merge(app));
        }
        tauri::RunEvent::ExitRequested { code, .. } => {
            assert_eq!(code, Some(0));
            if let Some(anchor) = anchor {
                assert!(bridge.revoked.load(Ordering::SeqCst));
                assert!(CodexRuntimeHost::isolated_exit_test_sidecar_reaped(anchor));
                marker("sidecar-reaped");
            }
            marker("exit-requested");
        }
        tauri::RunEvent::Exit => {
            codex_runtime_tauri::shutdown_on_exit(app);
            marker("exit-event");
        }
        _ => {}
    });
    assert_eq!(code, 0);
    marker("loop-returned");
}

/// Round-128 diagnostics: persist a close-path log line to both the
/// dev terminal (`eprintln!`) and the app_log JSONL file. The file
/// sink is fire-and-forget so close-path diagnostics survive process
/// exit and can be inspected after the fact.
fn diag_close(message: &str) {
    eprintln!("[YH-EXIT] {message}");
    let payload = serde_json::json!({ "message": message });
    tauri::async_runtime::spawn(async move {
        let _ = kaya_core::app_log::io::append_line("close", "debug", payload).await;
    });
}

/// Round-128 diagnostics: JS-side close-path logging. Placed in its
/// own submodule so Tauri's `generate_handler!` macro doesn't collide
/// with the `#[tauri::command]` expansion in the same module as the
/// invoke handler table.
mod js_debug_tauri {
    /// Reaches the dev terminal even when WebView `console.log` is
    /// swallowed by the dev-server log noise. The message is prefixed
    /// with `[YH-JS]` so it lines up with the Rust `[YH-EXIT]` logs.
    /// Also persisted to app_log so the close path can be inspected
    /// after the process exits.
    ///
    /// review 修复(security):release 构建(`cfg(not(debug_assertions))`)
    /// 下为 no-op —— 该命令把任意前端字符串写进 `~/.kaya/logs/`(LLM
    /// trusted-read root 内),被污染的前端可往 LLM 可读区注入伪造日志
    /// 行。命令注册保留,前端 invoke 不报错;debug 构建维持原有诊断。
    #[tauri::command]
    pub fn js_debug(message: String) {
        #[cfg(debug_assertions)]
        {
            eprintln!("[YH-JS] {message}");
            // Fire-and-forget: app_log I/O is spawn_blocking; we don't want
            // to block the JS close path on disk. Failure is silently
            // ignored — the eprintln above is the primary diagnostic sink.
            let payload = serde_json::json!({ "message": message });
            tauri::async_runtime::spawn(async move {
                let _ = kaya_core::app_log::io::append_line("close", "debug", payload).await;
            });
        }
        #[cfg(not(debug_assertions))]
        {
            let _ = message; // release no-op,见上面 doc comment
        }
    }
}

// ─── Config helpers (round-7) ───────────────────────────────────────────────
//
// Read `~/.kaya/config.toml` so the Tauri desktop app respects
// `kaya config set run_shell.<key> …` settings that the CLI user already
// applied. The full Config struct lives in `crates/kaya-cli/src/config.rs`
// (CLI-only because it carries the `set` / `unset` / `lookup` subcommands);
// here we read just the keys that affect run_shell. Missing file → None
// (caller falls back to defaults). Parse error → None + eprintln (we never
// want a corrupted config.toml to break app startup).

#[derive(serde::Deserialize, Default)]
struct TauriSideConfig {
    #[serde(default)]
    run_shell: TauriSideRunShellConfig,
}

#[derive(serde::Deserialize, Default)]
struct TauriSideRunShellConfig {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    timeout_secs: Option<u64>,
    #[serde(default)]
    output_cap_bytes: Option<u64>,
}

async fn initialize_coordination(
    home_path: &std::path::Path,
    home: &str,
) -> Option<kaya_core::coordination::engine::CoordinationEngine> {
    let device = match remote_tauri::ensure_device_identity(home).await {
        Ok(device) => device,
        Err(error) => {
            eprintln!("kaya: device identity unavailable; coordination disabled: {error}");
            return None;
        }
    };
    let (engine, actor) = match kaya_core::coordination::engine::CoordinationEngine::spawn(
        home_path
            .join(".kaya")
            .join("coordination")
            .join("work.sqlite3"),
        device.device_id,
    ) {
        Ok(parts) => parts,
        Err(error) => {
            eprintln!("kaya: coordination storage unavailable; coordination disabled: {error}");
            return None;
        }
    };
    engine.configure_home(home_path);
    if let Err(error) = engine.recover().await {
        eprintln!("kaya: coordination recovery failed; coordination disabled: {error}");
        let _ = actor.shutdown().await;
        return None;
    }
    agent_model_sync::refresh_coordination_model_catalog(&engine);
    // JoinHandle drop 只 detach；Engine 持有的 sender 让 actor 活到 app 退出。
    drop(actor);
    Some(engine)
}

fn read_side_config(home: &std::path::Path) -> Option<TauriSideConfig> {
    let path = home.join(".kaya").join("config.toml");
    if !path.exists() {
        return None;
    }
    match std::fs::read_to_string(&path) {
        Ok(text) => match toml::from_str::<TauriSideConfig>(&text) {
            Ok(cfg) => Some(cfg),
            Err(e) => {
                eprintln!("kaya: ignoring config.toml parse error: {e}");
                None
            }
        },
        Err(e) => {
            eprintln!("kaya: ignoring config.toml read error: {e}");
            None
        }
    }
}

fn read_run_shell_cwd_from_config(home: &std::path::Path) -> Option<String> {
    read_side_config(home).and_then(|c| c.run_shell.cwd)
}

fn read_run_shell_caps_from_config(home: &std::path::Path) -> (u64, u64) {
    let defaults = (
        kaya_core::llm::tools::run_shell::DEFAULT_TIMEOUT_SECS,
        kaya_core::llm::tools::run_shell::DEFAULT_OUTPUT_CAP_BYTES,
    );
    // review 修复:CLI 的 `Config::load` 会拒绝超限值,桌面端这里直接读
    // 原始值(手改 config.toml 可绕过校验),统一经共享 clamp 压到
    // `1..=60` / `1..=1 MiB` 界内再喂给 RunShellTool —— 两侧一致。
    match read_side_config(home) {
        Some(c) => kaya_core::llm::tools::run_shell::clamp_run_shell_caps(
            c.run_shell.timeout_secs.unwrap_or(defaults.0),
            c.run_shell.output_cap_bytes.unwrap_or(defaults.1),
        ),
        None => defaults,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[tokio::test]
    async fn coordination_initialization_failure_does_not_panic() {
        let directory = tempfile::tempdir().expect("tempdir");
        let not_a_home = directory.path().join("home-file");
        std::fs::write(&not_a_home, "not a directory").expect("home file");
        let result = initialize_coordination(&not_a_home, &not_a_home.to_string_lossy()).await;
        assert!(result.is_none());
    }

    /// Regression guard for round-7: when the user has a config.toml with
    /// `run_shell.timeout_secs = 30`, the desktop app's `RunShellTool`
    /// must pick up the configured value (was silently hardcoded to
    /// `DEFAULT_TIMEOUT_SECS` before round-7). Mirrors the CLI's
    /// `llm_setup_uses_canonical_helpers` lock — a future "let's just
    /// inline a fallback" PR that drops the config read fails here.
    #[test]
    fn read_run_shell_caps_from_config_picks_up_user_values() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let cfg_dir = home.join(".kaya");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let cfg_path = cfg_dir.join("config.toml");
        let mut f = std::fs::File::create(&cfg_path).unwrap();
        writeln!(
            f,
            "[run_shell]\ntimeout_secs = 30\noutput_cap_bytes = 65536\n"
        )
        .unwrap();
        let (timeout, cap) = read_run_shell_caps_from_config(home);
        assert_eq!(timeout, 30);
        assert_eq!(cap, 65536);
    }

    /// review 修复:手改 config.toml 写入超限值(CLI `Config::load` 会拒绝,
    /// 桌面端只读不校验)—— 必须被 clamp 到 CLI 同一组界内,不能直通
    /// RunShellTool。
    #[test]
    fn read_run_shell_caps_from_config_clamps_out_of_range_values() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let cfg_dir = home.join(".kaya");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let cfg_path = cfg_dir.join("config.toml");
        std::fs::write(
            &cfg_path,
            "[run_shell]\ntimeout_secs = 9999\noutput_cap_bytes = 9999999999\n",
        )
        .unwrap();
        let (timeout, cap) = read_run_shell_caps_from_config(home);
        assert_eq!(timeout, 60, "timeout 必须 clamp 到 60s 上界");
        assert_eq!(cap, 1_048_576, "output cap 必须 clamp 到 1 MiB 上界");
    }

    #[test]
    fn read_run_shell_caps_from_config_falls_back_to_defaults_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let (timeout, cap) = read_run_shell_caps_from_config(home);
        assert_eq!(
            timeout,
            kaya_core::llm::tools::run_shell::DEFAULT_TIMEOUT_SECS
        );
        assert_eq!(
            cap,
            kaya_core::llm::tools::run_shell::DEFAULT_OUTPUT_CAP_BYTES
        );
    }

    /// Round-7: the canonical `resolve_shell()` is the single source of
    /// truth for SHELL resolution — used by both `lib.rs::setup` and the
    /// CLI's `llm_setup.rs`. If a future PR drops the helper call here
    /// and inlines `std::env::var("SHELL").unwrap_or(...)` again (the
    /// bug round-7 caught — empty `$SHELL` crashed run_shell with
    /// "exec format error"), this compile-time pin fails loudly.
    #[test]
    fn tauri_setup_uses_canonical_helpers() {
        let _: fn() -> String = kaya_core::pty::resolve_shell;
        let _: fn(Option<&str>) -> String = kaya_core::pty::resolve_yh_cwd;
    }

    // ─── Round-122 capabilities 最小化 tripwire tests ──────────────
    //
    // 锁住: capabilities/default.json 只含 4 条 permission, lib.rs 不再
    // init 4 个 dead Tauri plugin (dialog / fs / shell / store). 任何人
    // 加回死 plugin init() 或扩 capabilities 子集都立刻 fail.
    //
    // 配套 spec: docs/superpowers/specs/2026-07-16-capabilities-minimization-design.md

    /// 解析 capabilities/default.json, 验证只含 4 条 permission.
    ///
    /// `core:window:allow-destroy` 是必需项 (round-129): 我们的前端源码
    /// 从不直接调用 `destroy()` 完成红 X 关闭, 但 `@tauri-apps/api` 的
    /// `onCloseRequested` wrapper (node_modules/.../window.js) 在任何
    /// 未 preventDefault 的 close 之后内部执行 `await this.destroy()` —
    /// 这个调用对 frontend grep 不可见. round-84 首次授予该权限
    /// ("X button now closes"); round-122 误判 "前端 0 调用" 将其删除,
    /// 导致 v1.1.8+ 红 X 确认后 ACL 静默拒绝 destroy, 应用不关闭;
    /// round-128 误诊为 dev-build default close 失效. 此断言防止
    /// 未来的 capabilities 收窄再次误删.
    #[test]
    fn capabilities_default_has_exactly_5_permissions() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("capabilities")
            .join("default.json");
        let json = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let v: serde_json::Value =
            serde_json::from_str(&json).expect("parse capabilities/default.json");
        let perms = v["permissions"]
            .as_array()
            .expect("permissions must be an array");
        let names: Vec<&str> = perms
            .iter()
            .map(|p| p.as_str().expect("each permission is a string"))
            .collect();

        assert_eq!(
            perms.len(),
            5,
            "expected exactly 5 permissions (core:default + core:window:allow-close + core:window:allow-destroy + opener:allow-open-url + opener:allow-default-urls), got {}: {:?}",
            perms.len(),
            names
        );
        assert!(names.contains(&"core:default"), "core:default must remain");
        assert!(
            names.contains(&"core:window:allow-close"),
            "core:window:allow-close must remain"
        );
        assert!(
            names.contains(&"core:window:allow-destroy"),
            "core:window:allow-destroy must remain (round-129: Tauri's JS onCloseRequested wrapper internally calls destroy() — see test doc comment)"
        );
        assert!(
            names.contains(&"opener:allow-open-url"),
            "opener:allow-open-url must remain"
        );
        // round-145: allow-open-url 无 scope,tauri-plugin-opener v2.5.4 的
        // open_url 命令要求 URL 命中 allow-scope 条目,否则 ForbiddenUrl →
        // 菜单「产品文档」/聊天外链/FDA 链接全部静默失效。allow-default-urls
        // 提供 http/https/mailto/tel 的默认应用 scope,缺它 open_url 恒失败。
        assert!(
            names.contains(&"opener:allow-default-urls"),
            "opener:allow-default-urls must remain (round-145: without it open_url has an empty allow scope and rejects every URL with ForbiddenUrl — Help→产品文档 and all openExternalUrl callers silently do nothing)"
        );
    }

    /// 验证 lib.rs 不再 init 4 个 dead plugin.
    /// 用运行时拼接字符串, 避免本测试本身的源码被 match 上.
    #[test]
    fn no_dead_tauri_plugin_init_in_lib_rs() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("lib.rs");
        let src = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));

        // 死 plugin — 任何 init() 残留立刻 fail. 字符串拼接避免本测试
        // 源码内的 init() 字面量被错误匹配. 错误消息也避免包含被检测
        // 字符串, 防止 assert! 自匹配.
        let dead_prefix = "tauri_plugin_";
        let dialog_init = format!("{}{}", dead_prefix, "dialog::init()");
        let fs_init = format!("{}{}", dead_prefix, "fs::init()");
        let shell_init = format!("{}{}", dead_prefix, "shell::init()");
        let store_init = format!("{}{}", dead_prefix, "store::Builder");
        let opener_init = format!("{}{}", dead_prefix, "opener::init()");

        assert!(
            !src.contains(&dialog_init),
            "dead dialog plugin init() found in lib.rs (round-122)"
        );
        assert!(
            !src.contains(&fs_init),
            "dead fs plugin init() found in lib.rs (round-122)"
        );
        assert!(
            !src.contains(&shell_init),
            "dead shell plugin init() found in lib.rs (round-122)"
        );
        assert!(
            !src.contains(&store_init),
            "dead store plugin init() found in lib.rs (round-122)"
        );

        // 必须保留的 plugin
        assert!(
            src.contains(&opener_init),
            "required opener init() missing in lib.rs"
        );
    }

    /// Round-128: three-way contract of the ExitRequested hook. The
    /// red-X regression (process zombie after last window destroyed)
    /// was caused by intercepting `code: None` unconditionally; these
    /// three cases lock the fixed decision table.
    #[test]
    fn exit_intercept_decision_table() {
        // 1. Programmatic exit (JS ack via app_exit_after_merge, or the
        //    emit-failure fallback app.exit(1)): always allow through.
        assert!(!exit_request_needs_merge_intercept(Some(0), 1));
        assert!(!exit_request_needs_merge_intercept(Some(1), 1));
        assert!(!exit_request_needs_merge_intercept(Some(0), 0));
        // 2. Last window already destroyed (red X / ⌘W close paths):
        //    WebView is dead, no JS to ack — intercepting here was the
        //    round-128 zombie bug. Must allow through.
        assert!(!exit_request_needs_merge_intercept(None, 0));
        // 3. Genuine ⌘Q / system shutdown with a live WebView: this is
        //    the round-119 merge-intercept case — prevent_exit + emit
        //    "app-exit-requested" so JS drains history and acks.
        assert!(exit_request_needs_merge_intercept(None, 1));
        assert!(exit_request_needs_merge_intercept(None, 3));
    }

    /// Round-137: deep-link plugin 必须注册 + handler 必须接线。
    /// 源文件 tripwire —— 防止后续 PR 误删(删掉后 OAuth 回调静默丢失,
    /// 用户扫码后 kaya 永远没反应,跟 round-130 dogfood 失败一个症状)。
    /// 跟 `no_dead_tauri_plugin_init_in_lib_rs` 一样用运行时拼接,
    /// 避免本测试自身的 assert 字符串被 include_str! 匹配上(自匹配
    /// 会让 tripwire 在误删后仍绿,形同虚设)。
    #[test]
    fn deep_link_plugin_and_handler_wired() {
        let src = include_str!("lib.rs");
        let plugin_init = format!("{}{}", "tauri_plugin_", "deep_link::init()");
        let handler_call = format!("{}{}", "auth_tauri::", "register_deep_link_handler");
        assert!(
            src.contains(&plugin_init),
            "deep-link plugin init() missing in lib.rs (round-137)"
        );
        assert!(
            src.contains(&handler_call),
            "register_deep_link_handler not wired in lib.rs setup (round-137)"
        );
        // review 修复:原来用 `conf.contains("\"kaya\"")` / `"kaya-dev"` 做
        // 断言,但两个 conf 的 productName 本身就是 "kaya" / "kaya-dev",
        // 删掉 deep-link schemes 后断言照样命中 —— 形同虚设。改为解析
        // JSON 直取 plugins.deep-link.desktop.schemes 数组,删掉 schemes
        // 配置这里一定变红。
        let conf: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json"))
            .expect("parse tauri.conf.json");
        let prod_schemes = conf["plugins"]["deep-link"]["desktop"]["schemes"]
            .as_array()
            .expect("tauri.conf.json missing plugins.deep-link.desktop.schemes (round-137)");
        assert!(
            prod_schemes.iter().any(|s| s == "kaya"),
            "tauri.conf.json deep-link schemes must contain \"kaya\" (round-137), got {prod_schemes:?}"
        );
        let dev_conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.dev.conf.json"))
                .expect("parse tauri.dev.conf.json");
        let dev_schemes = dev_conf["plugins"]["deep-link"]["desktop"]["schemes"]
            .as_array()
            .expect("tauri.dev.conf.json missing plugins.deep-link.desktop.schemes (round-137)");
        assert!(
            dev_schemes.iter().any(|s| s == "kaya-dev"),
            "tauri.dev.conf.json deep-link schemes must contain \"kaya-dev\" (round-137), got {dev_schemes:?}"
        );
    }

    /// 2026-10-26 Task 6(spec §10.2):零内容请求事件的两条只读命令必须
    /// 在 `invoke_handler!` 里注册 —— 漏注册时前端 `invoke` 直接报
    /// "command not found",设置页的请求统计整块空白,没有任何编译期信号。
    /// 源文件 tripwire(同 deep_link_plugin_and_handler_wired 模式):用
    /// 运行时拼接避免本测试自身的字面量被 include_str! 匹配上(自匹配
    /// 会让 tripwire 在漏注册后仍绿,形同虚设)。
    #[test]
    fn gateway_request_read_commands_are_registered() {
        let src = include_str!("lib.rs");
        for tail in ["stats", "events"] {
            let entry = format!("{}{}{}", "gateway_tauri::gateway_request_", tail, ",");
            assert!(
                src.contains(&entry),
                "gateway_request_{tail} not registered in invoke_handler! (Task 6)"
            );
        }
    }

    #[test]
    fn intl_google_oauth_command_and_provider_loader_are_wired() {
        let src = include_str!("lib.rs");
        let cmd = format!("{}{}", "auth_tauri::auth_start_", "google,");
        let loader = format!("{}{}", "auth_tauri::load_persisted_provider_", "into_state");
        assert!(
            src.contains(&cmd),
            "auth_start_google missing from invoke_handler! in lib.rs"
        );
        assert!(
            src.contains(&loader),
            "load_persisted_provider_into_state missing from setup in lib.rs"
        );
    }
}
