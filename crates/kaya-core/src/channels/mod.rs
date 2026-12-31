//! IM channel 核心(spec: docs/superpowers/specs/2026-08-21-im-channels-design.md)。
//!
//! Task 1 范围仅限骨架:`ChannelKind` 渠道枚举、`session_key`
//! 「渠道:会话 id」复合键、以及 IM chat_id → kaya 会话 id 的
//! 持久化映射(`session_map`)。dedup / sink / inbound 等后续
//! Task 另行实现。

pub mod dedup;
pub mod events_sink;
pub mod feishu;
pub mod feishu_provision;
// 2026-08-22:飞书 WS 收事件自研(头注释有完整背景),替代 open-lark
// ws_client 的强类型事件反序列化(user_id=null 时整条事件被 SDK 丢弃)。
pub mod feishu_ws;
pub mod inbound;
pub mod mirror_target;
// 2026-09-05 review:提示类出站文本(不支持的消息类型 / 空文本引导)
// 的冷却门与文案,feishu / inbound / 接线层共用。
pub mod notice;
pub mod outbound;
pub mod session_map;
// 2026-09-20:Slack 通道(Socket Mode + Web API),对齐飞书形态。
pub mod slack;
pub mod wecom;

pub use events_sink::{
    new_shared_tab_titles, spawn_writer, tab_display, ChannelEventSink, SharedTabTitles, SinkItem,
};
pub use feishu::{
    build_lark_client, run_feishu_bot, run_feishu_bot_with_client, run_feishu_bot_with_client_live,
    CardAction, FeishuConfig, FeishuTransport,
};
// Task 11(2026-08-22):飞书扫码即连 Device Flow 一键创建应用。
pub use feishu_provision::{
    poll_device_authorization, start_device_authorization, DeviceAuthStart, ProvisionPolling,
    ProvisionResult,
};
// 2026-09-05 review:接收侧活性观测(channel_status 用,见 feishu_ws.rs)。
pub use feishu_ws::{LivenessTracker, WsLiveness};
pub use inbound::{handle_inbound, ClientFactory, TurnConfig};
pub use outbound::{next_generation, ChannelTransport, OutboundUpdate};
pub use session_map::SessionMap;
pub use wecom::{
    new_shared, run_wecom_bot, run_wecom_bot_with_shared, WecomConfig, WecomTransport,
};

/// 入站 IM 消息(Task 4 简报:定义在 mod.rs,Task 5/6 经
/// `channels::InboundMessage` 引用)。
///
/// - `kind` / `chat_id`:路由用「渠道:会话 id」复合键的两半。
/// - `msg_id`:平台侧消息 id,入站管线据此去重(断线重连重投)。
/// - `text`:原始用户输入,**未经 guard** —— 脱敏/截断在
///   `inbound::handle_inbound` 内做。
/// - `sender`:平台侧发送者用户标识(飞书 open_id「ou_」前缀 /
///   企微 userid)。chat_id 是**会话**标识(p2p 单聊对方即会话、
///   群聊多成员共享),不能反推个人身份;spec §3.3 的按用户准入
///   allowlist 用它过滤(Task 6 fix round 1 补上)。session key
///   仍由 chat_id 构成,不掺 sender。
#[derive(Clone, Debug)]
pub struct InboundMessage {
    pub kind: ChannelKind,
    pub chat_id: String,
    pub msg_id: String,
    pub text: String,
    pub sender: String,
}

/// WS 入站多路(Task 12,2026-08-22):消息事件 vs 卡片回调。
///
/// 飞书 WS 数据帧里混有两类入站:`im.message.receive_v1` 消息事件与
/// `card.action.trigger` 卡片按钮回调(授权卡片的批准/拒绝)。分发侧
/// (feishu_ws.rs)按 payload 内容解析成对应变体;接线层
/// (channel_tauri.rs)的 raw_rx 循环 match 两路 —— Message 走原
/// dispatch_inbound,Card 由 Task 14 路由 grant 决议。
/// 2026-09-20 起 Slack(Block Kit 交互回调)同样走 Card 变体
/// (CardAction 与飞书共用,见 slack.rs);wecom 不处理卡片,其入站
/// 经适配统一包成 `WsInbound::Message`。
///
/// 2026-09-05 review:新增 `Unsupported` —— 消息事件本身合法但
/// 类型无法提取文本(图片 / 文件 / 合并转发 / 表情等)。此前这类
/// 消息被静默丢弃,用户视角是「机器人挂了」。接线层应:准入过滤
/// (同 Message 的 allowlist)→ `notice::notice_cooldown_ok` 冷却 →
/// `transport.push_text(chat_id, notice::unsupported_type_hint(locale))`。
pub enum WsInbound {
    Message(InboundMessage),
    Card(CardAction),
    Unsupported(UnsupportedContent),
}

/// 无法提取文本的消息事件(2026-09-05 review)。带齐准入与回复路由
/// 所需的全部字段 —— 接线层不需要再去碰原始 payload。
#[derive(Clone, Debug)]
pub struct UnsupportedContent {
    pub kind: ChannelKind,
    pub chat_id: String,
    /// 平台消息 id(接入 dedup 可防断线重投重复提示;空串 = 平台未下发)。
    pub msg_id: String,
    /// 平台 message_type 原文("image" / "file" / "merge_forward" …),
    /// 冷却 key 与日志观测用。
    pub msg_type: String,
    /// 发送者平台标识(准入 allowlist 判定用,同 InboundMessage.sender)。
    pub sender: String,
}

/// 入站渠道类型。飞书 / 企业微信 / Slack 三个内置 IM 渠道,外加
/// `Remote`(2026-09-15,远程控制 Phase 0-A,spec:
/// docs/superpowers/specs/2026-09-15-remote-access-design.md §4.4):
/// 远程端(浏览器 / APP,云中继)的 `chat_send` 命令帧适配成
/// `InboundMessage { kind: Remote, .. }` 复用同一入站管线 ——
/// 管线只经 `as_str` / `session_key` 消费 kind,对新 kind 天然通用。
///
/// 只增不破:新增变体是安全的(复合键按 `as_str` 前缀天然隔离);
/// 改变体 / 字符串是破坏性变更(sessions.json 落盘前缀即丢映射)。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChannelKind {
    Feishu,
    Wecom,
    /// 2026-09-20 Slack 通道(Socket Mode + Web API)。
    Slack,
    /// 远程控制(云中继)。不是 IM 渠道:无 bot 长连接、无平台
    /// msg_id(msg_id 取命令帧的 cmd_id);入站管线(dedup /
    /// guard / 会话映射 / abort 注册)与 IM 完全同构。
    Remote,
}

impl ChannelKind {
    /// 复合键前缀与落盘命名共用的稳定字符串标识 —— 一旦有数据
    /// 落盘(sessions.json 的 key 前缀),改字符串即等于丢映射,
    /// 视为破坏性变更。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Feishu => "feishu",
            Self::Wecom => "wecom",
            Self::Slack => "slack",
            Self::Remote => "remote",
        }
    }

    /// `as_str` 的逆映射(2026-09-15,Phase 0-A)。fail closed:
    /// 未知字符串一律 None,不猜 —— 调用方据此区分「本进程可识别
    /// 的落盘前缀」与「外来 / 未来版本写入的 key」。
    ///
    /// 注意:src-tauri `channel_tauri.rs::parse_channel_kind` 是
    /// `channel_start` 的入口解析,**有意只接受 feishu / wecom /
    /// slack**(IM 渠道启动需要平台凭据,remote 无 bot 可启动);
    /// 两者不是同一契约,不要据此「对齐」删掉那边的拒绝分支。
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "feishu" => Some(Self::Feishu),
            "wecom" => Some(Self::Wecom),
            "slack" => Some(Self::Slack),
            "remote" => Some(Self::Remote),
            _ => None,
        }
    }
}

/// 「渠道:chat_id」复合键 —— sessions.json 与内存查找统一用它,
/// 避免不同渠道的 chat_id 撞 key。
pub fn session_key(kind: ChannelKind, chat_id: &str) -> String {
    format!("{}:{chat_id}", kind.as_str())
}

/// B4(2026-08-26):连接级错误的共享槽 —— 桌面 `channel_status` 的
/// `last_error` 此前只在 bot task **终结**时由 wrapper 写入,WS 重连
/// 循环(feishu.rs / wecom.rs)把每次连接错误吞进指数退避,bot task
/// 永不终结 → 渠道「假显运行中」但入站全死(2026-08-22 事故后只有
/// stderr 观测,UI 不可见)。现在重连循环把实时错误写进这个与
/// `ChannelState.inner.last_error` 共享的槽。用 parking_lot Mutex
/// (与接线层 `Inner.last_error` 同类型;无毒化问题,适合跨 task 共享)。
pub type ConnErrorSlot = Option<std::sync::Arc<parking_lot::Mutex<Option<String>>>>;

/// 重连循环的 connect 工厂产出的 future 形态(review R2 W2,2026-09-01):
/// 普通 FnMut 每轮 clone 捕获、产出 'static + Send 的 boxed future ——
/// async closure 借捕获跨 await 会触发 "Send/AsyncFnMut is not general
/// enough",故用此形态(feishu 重连循环与其测试注入共用)。
pub(crate) type ConnectFut =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>;

/// 一次连接/协商失败:错误写进共享槽(覆盖上一次,status 始终显示
/// 最新错误)。
pub(crate) fn record_conn_error(slot: &ConnErrorSlot, err: &str) {
    if let Some(m) = slot {
        *m.lock() = Some(err.to_string());
    }
}

/// 一次连接成功建立:清掉共享槽里的残留错误(渠道恢复健康的信号)。
pub(crate) fn clear_conn_error(slot: &ConnErrorSlot) {
    if let Some(m) = slot {
        *m.lock() = None;
    }
}

/// 连接错误落 app_log 的去重器(2026-08-26,Windows 排障刚需):Windows
/// release 构建是 windows_subsystem="windows",eprintln 没有任何接收方,
/// 重连循环的连接错误在 Windows 上完全不可见(macOS 还能从终端启动看到)。
/// 这里把错误追加进 app_log(Settings → AppLog 可见),但只在错误文本
/// **变化**时记一行 —— 退避重试每轮拿同一个错误,不闸会把日志刷爆。
/// 例外:连接稳定运行过(CONNECTION_STABLE)后 `reset()` 清零,恢复后
/// 的同文本复发作为新事件再记(调用点在 feishu.rs / wecom.rs 重连循环,
/// 必须先于 log_on_change)。`should_log` 是纯函数可单测;I/O 薄壳静默
/// 失败(日志写失败绝不能影响重连主链路,失败也不记「已记」、下轮重试)。
#[derive(Default)]
pub(crate) struct ConnErrorLog(Option<String>);

impl ConnErrorLog {
    /// 与上次记录的错误不同 → true。同一错误持续重连只记第一行;
    /// 错误文本变化(故障形态切换)再记一行。
    pub(crate) fn should_log(&self, err: &str) -> bool {
        self.0.as_deref() != Some(err)
    }

    /// 连接曾稳定运行(CONNECTION_STABLE)后清零 —— 恢复后的下一次故障
    /// 是新事件,即使错误文本与上次相同也要再记一行;否则「断→恢复→
    /// 同样的断」的第二次事故会被永久吞掉(2026-08-26 review)。调用点
    /// 与 backoff 重置同处 —— 那里就是「这次连接算健康」的判定点。
    pub(crate) fn reset(&mut self) {
        self.0 = None;
    }

    pub(crate) async fn log_on_change(&mut self, kind: &str, err: &str) {
        self.log_event_on_change("conn_error", kind, err).await;
    }

    /// 同 [`log_on_change`],但事件名可指定(2026-08-31 review W2-2:
    /// 出站投递失败等消息级错误复用同一去重骨架,事件名与连接级
    /// `conn_error` 区分开,方便 grep)。
    pub(crate) async fn log_event_on_change(&mut self, event: &str, kind: &str, err: &str) {
        if !self.should_log(err) {
            return;
        }
        // 落盘成功才更新去重态:append 失败(磁盘满 / 权限)时下轮重试,
        // 不把这条错误静默吞掉(2026-08-26 review;静默失败仍是铁律——
        // 日志 I/O 绝不能影响重连主链路,只是失败不该记成「已记」)。
        if crate::app_log::io::append_line(
            "channel",
            "warn",
            serde_json::json!({ "event": event, "kind": kind, "error": err }),
        )
        .await
        .is_ok()
        {
            self.0 = Some(err.to_string());
        }
    }
}

// ─── 2026-08-31 review W2:网络兜底公共件 ─────────────────────────────

/// 消息级告警落 app_log 的节流窗口:同 key 在窗口内只记第一行,
/// 防 dedup 拒重 / flush 失败 / 通知推送失败这类密集事件刷爆日志
/// (W2-4:这些事件此前只有 eprintln,Windows GUI 构建 stderr 无人接收
/// = 零观测;直写 app_log 又会洪水,故节流)。
const WARN_THROTTLE_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

/// 节流状态:全局一份(消息级事件低频,跨实例共享同一窗口即可)。
/// parking_lot 无毒化问题;Instant 用 std 墙钟,不受 tokio paused
/// time 影响(测试语义稳定)。HashMap::new 非 const,用 LazyLock 包裹。
///
/// 2026-08-31 review R1 W2:键从「每观测点一个静态字符串」复合化为
/// 运行时组装的 String(观测点 + 渠道 + 错误文本,见
/// [`warn_throttle_key`])—— 此前同观测点 60s 内不同错误文本互吞
/// (故障形态切换无留痕)、飞书/企微同名观测点跨渠道互吞。
static WARN_THROTTLE: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<String, std::time::Instant>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

/// 节流键复合化(2026-08-31 review R1 W2):观测点 + 渠道 + 错误文本
/// 三元组。同观测点窗口内错误文本变化再放行一次(故障形态切换是新
/// 事件);飞书 / 企微同名观测点互不吞。渠道取 detail 的 "kind"
/// (入站侧字段名)或 "channel"(渠道侧字段名),错误文本取
/// "error";缺省字段记 "-" 占位。detail 里本就不放消息正文(见
/// [`log_channel_warn`] 约定),进键的文本与落盘 payload 同源,不引入
/// 新的日志口径。
fn warn_throttle_key(point: &str, detail: &serde_json::Value) -> String {
    let pick = |names: &[&str]| {
        names
            .iter()
            .find_map(|n| detail.get(*n).and_then(|v| v.as_str()))
            .unwrap_or("-")
    };
    format!(
        "{}|{}|{}",
        point,
        pick(&["kind", "channel"]),
        pick(&["error"])
    )
}

/// 节流纯判定(注入 now / window 可单测):同 key 窗口内只放行第一次。
/// 复合键含错误文本,文本高频变化时键会增多 —— 防御性封顶 64 键,
/// 新键超限时整表清零重计(窗口语义近似保留,防内存无界增长)。
pub(crate) fn warn_throttle_should_fire(
    map: &mut std::collections::HashMap<String, std::time::Instant>,
    key: &str,
    now: std::time::Instant,
    window: std::time::Duration,
) -> bool {
    match map.get(key) {
        Some(t) if now.duration_since(*t) < window => false,
        _ => {
            if !map.contains_key(key) && map.len() >= 64 {
                map.clear();
            }
            map.insert(key.to_string(), now);
            true
        }
    }
}

/// 消息级告警:app_log 节流落盘(Settings → AppLog 可见)。
/// 调用方照旧保留自己的 eprintln(macOS 终端启动可见);本函数只管
/// 「Windows GUI 构建下的唯一留痕」。I/O 失败静默 —— 日志绝不能
/// 影响主链路(同 ConnErrorLog 铁律)。
///
/// `key` 是节流观测点(静态字符串);实际节流键由 [`warn_throttle_key`]
/// 复合 detail 的渠道 / 错误文本字段 —— 同观测点窗口内文本变化再
/// 放行一次,同名观测点跨渠道不互吞(2026-08-31 review R1 W2)。
/// `event` 是 payload 里的事件名;`detail` 的其余字段原样合并进
/// payload。**不得**把消息正文 / sender 原文等不可信内容放进 detail
/// (遵守既有「不可信字符串不入日志」约定,标识符与长度可以)。
pub async fn log_channel_warn(key: &'static str, event: &str, detail: serde_json::Value) {
    let fire = {
        let mut map = WARN_THROTTLE.lock();
        let composite = warn_throttle_key(key, &detail);
        warn_throttle_should_fire(
            &mut map,
            &composite,
            std::time::Instant::now(),
            WARN_THROTTLE_WINDOW,
        )
    };
    if !fire {
        return;
    }
    let mut payload = detail;
    payload["event"] = serde_json::Value::String(event.to_string());
    let _ = crate::app_log::io::append_line("channel", "warn", payload).await;
}

/// 原子落盘 JSON(0o600 创建 + tmp + rename + fsync,2026-09-05 从
/// `session_map.rs::flush` 的 round-119 惯例抽出):dedup.json 等渠道
/// 状态文件共用。崩溃不会留下半截文件;rename 保留 tmp 的 mode 即
/// 最终权限位(同 session_map 注释:隐私敏感,绝不受 umask 放宽)。
pub async fn atomic_write_json_0600(path: std::path::PathBuf, json: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let tmp = path.with_extension("json.tmp");
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).truncate(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp).map_err(|e| e.to_string())?;
        // mode() 只管新建;崩溃残留的同名旧 tmp 可能是 0644,
        // truncate 复用前顺手收紧既有 inode 权限。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = f.metadata().map_err(|e| e.to_string())?;
            if m.permissions().mode() & 0o777 != 0o600 {
                let mut perms = m.permissions();
                perms.set_mode(0o600);
                std::fs::set_permissions(&tmp, perms).map_err(|e| e.to_string())?;
            }
        }
        use std::io::Write;
        f.write_all(json.as_bytes()).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        drop(f);
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
        Ok(())
    })
    .await
    .map_err(|e| format!("atomic_write_json_0600 spawn_blocking join error: {e}"))?
}

/// 重连退避的 ±20% 抖动(2026-08-31 review W2-7a):无 jitter 时
/// 断网恢复瞬间所有渠道/实例同相位重试(雷霆 herd)。纯函数注入
/// rand01 ∈ [0,1) 可单测;base 的指数翻倍节奏不变,jitter 只作用
/// 于当次 sleep 时长。
pub(crate) fn jittered_backoff(base: std::time::Duration, rand01: f64) -> std::time::Duration {
    let factor = 0.8 + 0.4 * rand01.clamp(0.0, 1.0);
    base.mul_f64(factor)
}

/// 进程内伪随机源(简单 LCG,避免为 ±20% jitter 新增 rand 依赖)。
/// 仅用于退避抖动 —— 与任何凭证 / 标识生成无关,无安全性要求。
pub(crate) struct BackoffJitter(u64);

impl BackoffJitter {
    pub(crate) fn new() -> Self {
        // 种子:墙钟纳秒 ⊕ pid —— 两次启动 / 两渠道实例错相位即可,
        // 不需要加密强度。
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as u64 ^ d.as_secs())
            .unwrap_or(0);
        Self(nanos ^ ((std::process::id() as u64) << 32) | 1)
    }

    /// 返回 [0,1) 的伪随机 f64(取高 53 位,与多数 LCG 实践一致)。
    pub(crate) fn next01(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 11) as f64) / ((1u64 << 53) as f64)
    }
}

// ─── 2026-09-20:重连循环 / 分片从 feishu.rs 上移(Slack 复用)────────

/// 重连指数退避:1s 起步,30s 封顶(与 wecom.rs 同节奏)。
/// (2026-09-20 从 feishu.rs 上移供 Slack 复用;wecom.rs 暂留私有副本。)
pub(crate) const RECONNECT_MIN: std::time::Duration = std::time::Duration::from_secs(1);
pub(crate) const RECONNECT_MAX: std::time::Duration = std::time::Duration::from_secs(30);

/// 一条连接存活超过该时长才把退避重置回 1s —— 防「秒断秒重连」抖动。
/// (2026-09-20 从 feishu.rs 上移供 Slack 复用。)
pub(crate) const CONNECTION_STABLE: std::time::Duration = std::time::Duration::from_secs(60);

/// 通用 IM 长连接重连循环(2026-09-20 从 feishu.rs 上移供 Slack 复用):
/// 指数退避 1s→30s + ±20% jitter,连接存活 ≥ CONNECTION_STABLE 才重置
/// 退避;观测三层(stderr + ConnErrorSlot + app_log 去重);Ok = 优雅
/// shutdown 立即退出。channel 参数只用于日志/app_log 的文本标签。
///
/// `connect` 每轮建立一条连接直至其结束,Err 退避重连,Ok = 优雅
/// shutdown 立即返回。拆出独立函数供测试注入 connect(2026-08-31
/// review R2 W2)。
///
/// R2 W2(优雅 shutdown 不再睡满 backoff):`run_ws_connection` 内部
/// 已消费 `shutdown.changed()` 后返回 Ok,外层 select 的 shutdown
/// 分支等不到**新的**变更 —— 若 Ok 也走退避分支,会睡满当次
/// backoff(抖动期可达 ~36s)才退出。照 wecom.rs 的 `Ok(()) =>
/// return` 同款处理。
pub(crate) async fn reconnect_loop<F>(
    channel: &'static str,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    last_error: ConnErrorSlot,
    mut connect: F,
) -> Result<(), String>
where
    F: FnMut(tokio::sync::watch::Receiver<bool>) -> ConnectFut,
{
    let mut backoff = RECONNECT_MIN;
    // 连接错误落 app_log 的去重器(2026-08-26):Windows GUI 构建 stderr
    // 无人接收,重连错误只在 app_log 里可查;同文本只记第一行防刷爆。
    let mut conn_err_log = ConnErrorLog::default();
    // 2026-08-31 review W2-7:退避 ±20% jitter(防多实例同相位重试)+
    // 连续失败计数(达阈值且疑似凭证错误时 last_error 升级为
    // 「请检查配置」文案;重连不停止,配置修复后自愈)。
    let mut jitter = BackoffJitter::new();
    let mut consecutive_failures: u32 = 0;
    loop {
        if *shutdown.borrow_and_update() {
            return Ok(());
        }
        let started = std::time::Instant::now();
        // 逐次 clone 传入(按值):future 借用 &mut 参数会触发
        // "AsyncFnMut is not general enough"(见调用点注释)。
        let res = connect(shutdown.clone()).await;
        // Ok = 优雅 shutdown(见函数头 R2 W2 注释):立即退出,不进
        // 退避 sleep。
        let Err(e) = &res else {
            return Ok(());
        };
        // 连接异常结束 → 退避重连;存活够久才重置退避,防抖动。
        // 顺序敏感(2026-08-26 review round-2):reset 必须先于下方的
        // log_on_change —— 终结这条稳定连接的错误(哪怕与上次同文本)
        // 是新事件,若先 log 后 reset,它会被旧去重态吞掉,紧接着重连
        // 成功的话该事故在 app_log 里完全无留痕。
        if started.elapsed() >= CONNECTION_STABLE {
            backoff = RECONNECT_MIN;
            conn_err_log.reset();
            consecutive_failures = 0;
        }
        // 观测三层(2026-08-26):stderr 一行(macOS 终端启动可见)+
        // last_error 共享槽(channel_status 实时可见)+ app_log 去重落盘
        // (Windows GUI 构建 stderr 无人接收,这是该平台唯一可查的留痕)。
        // 静默无限重试是设计语义,零观测不是(2026-08-22 事故教训)。
        consecutive_failures += 1;
        eprintln!("[channel] {channel} connection ended with error (will retry): {e}");
        // B4:同步写进共享观测槽 —— status.last_error 实时可见,
        // 不再等 bot 终结才由 wrapper 写入。
        // W2-7b:连续失败达阈值且错误带凭证/鉴权特征时,文案升级为
        // 「请检查配置」(重连仍继续;误报代价仅是一行提示文案)。
        let shown = credential_hint(e, consecutive_failures).unwrap_or_else(|| e.clone());
        record_conn_error(&last_error, &shown);
        // 2026-08-26:再落 app_log(Settings → AppLog 可见)—— Windows
        // GUI 构建 stderr 无人接收,eprintln 在该平台等于零观测。
        conn_err_log.log_on_change(channel, e).await;
        // W2-7a:±20% jitter 作用于当次 sleep;指数翻倍节奏(base)不变。
        tokio::select! {
            _ = tokio::time::sleep(jittered_backoff(backoff, jitter.next01())) => {}
            _ = shutdown.changed() => return Ok(()),
        }
        backoff = (backoff * 2).min(RECONNECT_MAX);
    }
}

/// 把超限终稿按 ≤limit 字符分片;优先在窗口内最后一个换行处断开,
/// 没有换行才硬切。分片重新拼接等于原文(不丢字符、不重排)。
/// (2026-09-20 从 feishu.rs 上移供 Slack 复用。)
pub(crate) fn split_text_chunks(full: &str, limit: usize) -> Vec<String> {
    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut count = 0usize;
    for ch in full.chars() {
        if count == limit {
            match current.rfind('\n') {
                // 窗口内有换行:换行后(含)的部分滚到下一个分片开头。
                Some(pos) => {
                    let tail = current.split_off(pos + 1);
                    chunks.push(std::mem::take(&mut current));
                    count = tail.chars().count();
                    current = tail;
                }
                None => {
                    chunks.push(std::mem::take(&mut current));
                    count = 0;
                }
            }
        }
        current.push(ch);
        count += 1;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// 连续失败达该阈值且错误文本带凭证/鉴权特征时,last_error 升级为
/// 「请检查配置」类文案(2026-08-31 review W2-7b)。**重连不停止**
/// —— 用户改完配置后渠道自愈,无需重启;文案升级只是观测改善。
pub(crate) const CREDENTIAL_HINT_THRESHOLD: u32 = 10;

/// 凭证/鉴权类错误的文本特征(小写子串匹配)。启发式:只影响观测
/// 文案,不改变重连行为 —— 误报的代价是一行提示性文案,可接受。
/// 覆盖:飞书端点协商(invalid app_secret / code=10003 等)、HTTP
/// 401/403、企微订阅被拒(errcode 非 0,绝大多数是 bot_id/secret 错)、
/// Slack auth.test / Web API 鉴权错误码(invalid_auth / not_authed /
/// account_inactive,2026-09-20 终评 M-2)。
///
/// 数字状态码("401"/"403")走边界匹配(2026-08-31 review R1 W2):
/// 裸子串会误命中 tungstenite close code 4401/4403、errcode=xx401、
/// 字节计数(「read 14013 bytes」)等更长数字的内嵌片段。
pub(crate) fn looks_like_credential_error(err: &str) -> bool {
    let lower = err.to_lowercase();
    const TEXT_MARKERS: &[&str] = &[
        "unauthorized",
        "forbidden",
        "invalid app",
        "app_secret",
        "invalid credential",
        "订阅被拒",
        "凭证",
        "鉴权",
        // Slack 鉴权错误码(Slack API 文档的固定拼写,下划线形态
        // 不会与飞书 / 企微的既有错误文本撞车)。
        "invalid_auth",
        "not_authed",
        "account_inactive",
    ];
    const CODE_MARKERS: &[&str] = &["401", "403"];
    TEXT_MARKERS.iter().any(|m| lower.contains(m))
        || CODE_MARKERS.iter().any(|c| contains_status_code(&lower, c))
}

/// 数字状态码的边界匹配(2026-08-31 review R1 W2):命中处前后必须
/// 是「非 ASCII 数字或字符串首尾」—— `HTTP 401` / `code=401` /
/// 串首的 `403 Forbidden` 放行;`4401`(close code)/
/// `errcode=12401` / `14013` 这类更长数字的内嵌片段不放行。
fn contains_status_code(lower: &str, code: &str) -> bool {
    lower.match_indices(code).any(|(i, _)| {
        let prev_is_digit = lower[..i]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_digit());
        let next_is_digit = lower[i + code.len()..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit());
        !prev_is_digit && !next_is_digit
    })
}

/// 达阈值且疑似凭证错误 → 把原始错误包成「请检查配置」文案返回;
/// 否则 None(调用方记原文)。重连节奏不受此影响。
pub(crate) fn credential_hint(err: &str, consecutive_failures: u32) -> Option<String> {
    if consecutive_failures >= CREDENTIAL_HINT_THRESHOLD && looks_like_credential_error(err) {
        Some(format!(
            "{err}(已连续失败 {consecutive_failures} 次,疑似凭证/鉴权配置问题,请检查渠道配置)"
        ))
    } else {
        None
    }
}

/// 卡片回调指纹(Task 13 定义格式)的解析结果(Task 14 路由消费)。
///
/// fingerprint 一律按 JSON parse 后**逐字段校验** —— 禁止字符串相等
/// 匹配:T12 解析层对 object 形 button value 有重序列化
/// (`Value::to_string`),key 顺序不保证(2026-08-22 主控裁决)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrantDecision {
    /// 本机 terminal_write 授权:`{"t":"tw","tab":..,"agent":..,"pid":..,"d":..}`。
    TerminalWrite {
        tab_id: String,
        agent_id: String,
        pid: i32,
        allow: bool,
    },
    /// 跨机 terminal_write 授权:`{"t":"tw","grant_id":..,"device_id":..,"pane_id":..,"agent_id":..,"generation":..,"d":..}`。
    RemoteTerminalWrite {
        grant_id: String,
        device_id: String,
        pane_id: String,
        agent_id: String,
        generation: String,
        allow: bool,
    },
    /// agent_config edit 授权:`{"t":"ce","conv":..,"agent":..,"path":..,"keys":[..],"d":..}`。
    ConfigEdit {
        conversation_id: String,
        agent_id: String,
        keys: Vec<String>,
        allow: bool,
    },
}

/// 解析卡片回调指纹(Task 13 组装的按钮 value JSON)。
///
/// fail closed:非 JSON / 缺字段 / 字段类型错 / 未知 `t` / 未知 `d`
/// 一律 None —— 指纹由本进程组装,解析失败即视为不可信输入,路由方
/// 只丢弃不回复。多出的未知字段容忍(向前兼容 —— 2026-09-06 起指纹
/// 多了 `iat` 签发时刻,见 [`grant_fingerprint_issued_at`])。
pub fn parse_grant_decision(fingerprint: &str) -> Option<GrantDecision> {
    let v: serde_json::Value = serde_json::from_str(fingerprint).ok()?;
    let obj = v.as_object()?;
    let get_str = |k: &str| obj.get(k)?.as_str();
    // "d" ∈ {"allow","deny"}:决议方向必须显式,缺省/未知不放行。
    let allow = match get_str("d")? {
        "allow" => true,
        "deny" => false,
        _ => return None,
    };
    match get_str("t")? {
        "tw" if obj.contains_key("grant_id")
            || obj.contains_key("device_id")
            || obj.contains_key("generation")
            || obj.contains_key("pane_id") =>
        {
            parse_remote_grant_decision(&get_str, allow)
        }
        "rtw" => parse_remote_grant_decision(&get_str, allow),
        "tw" => {
            let tab_id = get_str("tab")?.to_string();
            let agent_id = get_str("agent")?.to_string();
            // pid 必须是能放进 i32 的整数(浮点 / 字符串 / 超界 → None)。
            let pid = i32::try_from(obj.get("pid")?.as_i64()?).ok()?;
            Some(GrantDecision::TerminalWrite {
                tab_id,
                agent_id,
                pid,
                allow,
            })
        }
        "ce" => {
            let conversation_id = get_str("conv")?.to_string();
            let agent_id = get_str("agent")?.to_string();
            // path 是 T13 指纹格式的必备字段(不参与 grant 语义,但缺
            // path 的指纹不是我们生成的 → fail closed)。
            get_str("path")?;
            let keys: Vec<String> = obj
                .get("keys")?
                .as_array()?
                .iter()
                .map(|k| k.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()?;
            Some(GrantDecision::ConfigEdit {
                conversation_id,
                agent_id,
                keys,
                allow,
            })
        }
        _ => None,
    }
}

fn parse_remote_grant_decision<'a>(
    get_str: &dyn Fn(&str) -> Option<&'a str>,
    allow: bool,
) -> Option<GrantDecision> {
    let grant_id = get_str("grant_id")?;
    let device_id = get_str("device_id")?;
    let pane_id = get_str("pane_id")?;
    let agent_id = get_str("agent_id")?;
    let generation = get_str("generation")?;
    // 严格校验远程授权回调载荷：拒绝前后空白与非法标识，禁止将 AGY 路由至控制流。
    if [grant_id, device_id, pane_id, agent_id, generation]
        .iter()
        .any(|s| *s != s.trim())
        || !crate::remote::peer_protocol::is_valid_peer_id(grant_id)
        || !crate::remote::peer_protocol::is_valid_peer_id(device_id)
        || !crate::history::io::is_valid_tab_id(pane_id)
        || !crate::remote::peer_protocol::is_valid_peer_id(agent_id)
        || agent_id == crate::agents::catalog::ANTIGRAVITY_CLI_ID
        || !crate::remote::peer_protocol::is_valid_peer_generation(generation)
    {
        return None;
    }
    Some(GrantDecision::RemoteTerminalWrite {
        grant_id: grant_id.to_string(),
        device_id: device_id.to_string(),
        pane_id: pane_id.to_string(),
        agent_id: agent_id.to_string(),
        generation: generation.to_string(),
        allow,
    })
}

/// 卡片回调指纹的签发时刻(2026-09-06,授权卡片 TTL 加固):指纹 JSON
/// 里的 `iat`(unix 秒,由 events_sink 组装 GrantRequest 时写入)。
/// 返回 None = 旧格式指纹(无 `iat`)或解析失败 —— 调用方
/// (channel_tauri dispatch_card_action)按「已过期」处理:旧卡片一律
/// 不批准,只回「授权已过期」提示。
pub fn grant_fingerprint_issued_at(fingerprint: &str) -> Option<i64> {
    let v: serde_json::Value = serde_json::from_str(fingerprint).ok()?;
    v.get("iat")?.as_i64()
}

/// 在途回合来源(2026-09-06,host 回合「不抢」IM 回合用):
/// desktop = 桌面 `llm_chat` 发起;im = IM 渠道(`handle_inbound`)
/// 发起(含卡片批准补回合 / interaction host 注入等合成消息)。
///
/// 登记与 abort flag 注册同点(llm_chat 步骤 3 / handle_inbound
/// 步骤 5),覆写语义:同 conv 新回合覆盖旧标记 —— 该表只在
/// abort flag 条目存在(在途)时被消费,回合结束后的残留条目无害
/// (下一次注册自然覆写;条目数上限 = 历史 conv 数,可忽略)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnOrigin {
    Desktop,
    Im,
}

/// conv_id → 在途回合来源的共享表(tokio Mutex,与 abort_flags 同型
/// 先例)。桌面持有方是 src-tauri `ChannelState.inner`(ChannelState
/// 恒被 manage,llm_chat 与 channel_start 都拿得到)。
pub type TurnOriginMap =
    std::sync::Arc<tokio::sync::Mutex<std::collections::HashMap<String, TurnOrigin>>>;

#[cfg(test)]
mod tests {
    use super::*;

    /// as_str 是落盘 key 前缀的稳定契约,锁死字面量。
    #[test]
    fn channel_kind_as_str_is_stable() {
        assert_eq!(ChannelKind::Feishu.as_str(), "feishu");
        assert_eq!(ChannelKind::Wecom.as_str(), "wecom");
        // 2026-09-15 Phase 0-A:remote 前缀同样落盘(sessions.json),
        // 字面量锁死,只增不破。
        assert_eq!(ChannelKind::Remote.as_str(), "remote");
    }

    /// 未知 `"peer"` 等已退役前缀按 fail closed 返回 None。
    #[test]
    fn channel_kind_peer_is_rejected() {
        assert_eq!(ChannelKind::from_str("peer"), None);
    }

    /// from_str 是 as_str 的逆(2026-09-15 Phase 0-A):三变体
    /// roundtrip;未知 / 空串 / 大小写变体一律 None(fail closed,
    /// 不猜);feishu / wecom 的既有字符串语义不变。
    #[test]
    fn channel_kind_from_str_roundtrip_and_rejects_unknown() {
        for kind in [ChannelKind::Feishu, ChannelKind::Wecom, ChannelKind::Remote] {
            assert_eq!(ChannelKind::from_str(kind.as_str()), Some(kind));
        }
        assert_eq!(ChannelKind::from_str("remote"), Some(ChannelKind::Remote));
        assert_eq!(ChannelKind::from_str(""), None);
        assert_eq!(ChannelKind::from_str("Remote"), None, "大小写敏感,不猜");
        assert_eq!(ChannelKind::from_str("telegram"), None);
    }

    #[test]
    fn channel_kind_slack_roundtrip() {
        assert_eq!(ChannelKind::Slack.as_str(), "slack");
        assert_eq!(ChannelKind::from_str("slack"), Some(ChannelKind::Slack));
    }

    /// 复合键格式「<channel>:<chat_id>」—— session_map 测试用的
    /// "feishu:ou_x" 就是这个函数的产物。
    #[test]
    fn session_key_prefixes_channel() {
        assert_eq!(session_key(ChannelKind::Feishu, "ou_x"), "feishu:ou_x");
        assert_eq!(session_key(ChannelKind::Wecom, "wr_1"), "wecom:wr_1");
        // remote 复合键与 IM 同形态(spec §4.4:落 sessions.json 同表,
        // 按前缀天然隔离,不与 feishu / wecom 的 chat_id 撞 key)。
        assert_eq!(
            session_key(ChannelKind::Remote, "dev_session_1"),
            "remote:dev_session_1"
        );
    }

    // ── B4(2026-08-26)连接级错误共享槽:记录 / 覆盖 / 清零 ────────────
    // 重连循环本体依赖网络不测,测的是「记错误 / 清错误」的纯逻辑。

    #[test]
    fn conn_error_slot_records_overwrites_and_clears() {
        let slot: std::sync::Arc<parking_lot::Mutex<Option<String>>> = Default::default();
        let s: ConnErrorSlot = Some(slot.clone());
        record_conn_error(&s, "feishu ws 连接失败: x");
        assert_eq!(slot.lock().as_deref(), Some("feishu ws 连接失败: x"));
        // 后一次失败覆盖前一次(status 始终显示最新错误)。
        record_conn_error(&s, "feishu ws 心跳超时");
        assert_eq!(slot.lock().as_deref(), Some("feishu ws 心跳超时"));
        // 连接成功建立 → 清零(渠道恢复健康)。
        clear_conn_error(&s);
        assert!(slot.lock().is_none());
    }

    #[test]
    fn conn_error_slot_none_is_noop() {
        // 无槽(测试 / CLI 入口)时纯 no-op,绝不 panic。
        record_conn_error(&None, "x");
        clear_conn_error(&None);
    }

    #[test]
    fn conn_error_log_only_logs_on_change() {
        // 去重器纯状态机:同文本重连只记第一行,文本变化再记。
        let mut log = ConnErrorLog::default();
        assert!(log.should_log("超时"));
        log.0 = Some("超时".to_string());
        assert!(!log.should_log("超时"));
        assert!(log.should_log("拒绝"));
    }

    #[test]
    fn conn_error_log_reset_allows_relog_same_error() {
        // 连接稳定后 reset(2026-08-26 review):恢复后的同文本复发是
        // 新事件,必须再记 —— 否则「断→恢复→同样的断」的第二次事故
        // 在 Windows(GUI 构建无 stderr)上完全无留痕。
        let mut log = ConnErrorLog::default();
        assert!(log.should_log("超时"));
        log.0 = Some("超时".to_string());
        assert!(!log.should_log("超时"));
        log.reset();
        assert!(log.should_log("超时"));
    }

    // ── 2026-08-31 review W2:节流 / jitter / 凭证文案升级 ────────────

    #[test]
    fn warn_throttle_fires_once_per_window() {
        // key 参数是已复合好的键(观测点|渠道|错误文本,由
        // warn_throttle_key 组装,复合行为见下方专项测试)。
        let mut map = std::collections::HashMap::new();
        let t0 = std::time::Instant::now();
        let window = std::time::Duration::from_secs(60);
        assert!(warn_throttle_should_fire(&mut map, "k", t0, window));
        // 窗口内同 key 不再放行;不同 key 不受影响。
        assert!(!warn_throttle_should_fire(
            &mut map,
            "k",
            t0 + std::time::Duration::from_secs(30),
            window
        ));
        assert!(warn_throttle_should_fire(&mut map, "k2", t0, window));
        // 窗口过后同 key 再记一行(复发是新事件)。
        assert!(warn_throttle_should_fire(
            &mut map,
            "k",
            t0 + std::time::Duration::from_secs(61),
            window
        ));
    }

    /// 2026-08-31 review R1 W2:复合键区分渠道与错误文本 —— 同观测点
    /// 窗口内文本变化再放行一次,飞书/企微同名观测点不互吞;完全相同
    /// 的三元组窗口内仍只放行一次(节流本体语义不变)。
    #[test]
    fn warn_throttle_composite_key_distinguishes_channel_and_text() {
        let mut map = std::collections::HashMap::new();
        let t0 = std::time::Instant::now();
        let window = std::time::Duration::from_secs(60);
        let t1 = t0 + std::time::Duration::from_secs(1);
        assert!(warn_throttle_should_fire(
            &mut map,
            "pt|feishu|timeout",
            t0,
            window
        ));
        // 错误文本变化(故障形态切换)→ 再放行一次。
        assert!(warn_throttle_should_fire(
            &mut map,
            "pt|feishu|refused",
            t1,
            window
        ));
        // 同名观测点另一渠道 → 不互吞。
        assert!(warn_throttle_should_fire(
            &mut map,
            "pt|wecom|timeout",
            t1,
            window
        ));
        // 三元组完全相同 → 窗口内仍节流。
        assert!(!warn_throttle_should_fire(
            &mut map,
            "pt|feishu|timeout",
            t1,
            window
        ));
    }

    /// warn_throttle_key 的组装契约:kind 优先(入站侧字段名),
    /// channel 兜底(渠道侧字段名),缺省字段记 "-" 占位。
    #[test]
    fn warn_throttle_key_composes_point_channel_and_error() {
        let detail = serde_json::json!({"kind": "feishu", "error": "boom"});
        assert_eq!(warn_throttle_key("pt", &detail), "pt|feishu|boom");
        let detail = serde_json::json!({"channel": "wecom"});
        assert_eq!(warn_throttle_key("pt", &detail), "pt|wecom|-");
        let detail = serde_json::json!({"sender_len": 3});
        assert_eq!(warn_throttle_key("pt", &detail), "pt|-|-");
    }

    /// 防御性封顶:复合键含错误文本,文本高频变化时键会增多 ——
    /// 超 64 键整表清零重计,防内存无界增长。
    #[test]
    fn warn_throttle_caps_map_growth() {
        let mut map = std::collections::HashMap::new();
        let t0 = std::time::Instant::now();
        let window = std::time::Duration::from_secs(60);
        for i in 0..64 {
            assert!(warn_throttle_should_fire(
                &mut map,
                &format!("k{i}"),
                t0,
                window
            ));
        }
        assert_eq!(map.len(), 64);
        assert!(warn_throttle_should_fire(
            &mut map,
            "k-overflow",
            t0,
            window
        ));
        assert_eq!(map.len(), 1, "超限后整表清零只留新键");
    }

    #[test]
    fn jittered_backoff_stays_within_plus_minus_20_percent() {
        let base = std::time::Duration::from_secs(10);
        assert_eq!(jittered_backoff(base, 0.0), base.mul_f64(0.8));
        assert!(jittered_backoff(base, 0.9999) <= base.mul_f64(1.2));
        assert!(jittered_backoff(base, 0.5) >= base.mul_f64(0.99));
        assert!(jittered_backoff(base, 0.5) <= base.mul_f64(1.01));
        // 越界输入被 clamp,不产生负时长 / 超界。
        assert_eq!(jittered_backoff(base, -1.0), base.mul_f64(0.8));
        assert!(jittered_backoff(base, 2.0) <= base.mul_f64(1.2));
    }

    #[test]
    fn backoff_jitter_next01_stays_in_unit_interval() {
        let mut j = BackoffJitter::new();
        for _ in 0..1000 {
            let v = j.next01();
            assert!((0.0..1.0).contains(&v), "LCG 输出必须在 [0,1): {v}");
        }
    }

    #[test]
    fn credential_error_markers_cover_both_channels() {
        // 飞书端点协商失败形态(code=10003 / invalid app_secret)。
        assert!(looks_like_credential_error(
            "feishu ws 端点协商失败: code=10003 msg=invalid app_secret"
        ));
        // HTTP 401/403 与英文形态(边界形态:前后非数字)。
        assert!(looks_like_credential_error("HTTP 401 Unauthorized"));
        assert!(looks_like_credential_error("403 Forbidden"));
        assert!(looks_like_credential_error("code=401"));
        assert!(looks_like_credential_error("status: 403"));
        // 企微订阅被拒(errcode 非 0,绝大多数是凭据错)。
        assert!(looks_like_credential_error("wecom 订阅被拒: errcode=60011"));
        // 普通网络错误不误报。
        assert!(!looks_like_credential_error(
            "feishu ws 心跳超时,判定连接死亡"
        ));
        assert!(!looks_like_credential_error(
            "连接代理 127.0.0.1:7890 失败: refused"
        ));
    }

    /// 2026-08-31 review R1 W2 反向样本:裸数字 marker 的误报形态 ——
    /// 四位 WS close code / errcode 内嵌 / 字节计数不得命中。
    #[test]
    fn credential_numeric_markers_reject_embedded_digits() {
        assert!(!looks_like_credential_error(
            "feishu ws 连接被关闭: close code 4401"
        ));
        assert!(!looks_like_credential_error("ws closed with code 4403"));
        assert!(!looks_like_credential_error("feishu api errcode=12401"));
        assert!(!looks_like_credential_error(
            "read 14013 bytes then timeout"
        ));
    }

    #[test]
    fn credential_hint_only_after_threshold_and_marker() {
        // 未达阈值:None(记原文)。
        assert!(credential_hint("HTTP 401 Unauthorized", 3).is_none());
        // 达阈值但非凭证错误:None。
        assert!(
            credential_hint("心跳超时", CREDENTIAL_HINT_THRESHOLD).is_none(),
            "网络错误不应被升级成「请检查配置」"
        );
        // 达阈值 + 凭证特征:Some(原文 + 提示)。
        let hint =
            credential_hint("HTTP 401 Unauthorized", CREDENTIAL_HINT_THRESHOLD).expect("应升级");
        assert!(hint.contains("401"), "原始错误保留: {hint}");
        assert!(hint.contains("请检查渠道配置"), "提示文案: {hint}");
    }

    /// Slack 凭证错误形态(2026-09-20 终评 M-2):Socket Mode 握手与
    /// auth.test / Web API 返回的 invalid_auth / not_authed /
    /// account_inactive 必须命中 marker,达阈值后 last_error 升级为
    /// 「请检查配置」文案。
    #[test]
    fn credential_error_markers_cover_slack() {
        assert!(looks_like_credential_error(
            "slack socket mode handshake failed: auth.test: invalid_auth"
        ));
        assert!(looks_like_credential_error("slack auth.test: not_authed"));
        assert!(looks_like_credential_error(
            "slack chat.postMessage: account_inactive"
        ));
        // 未达阈值不升级(记原文)。
        assert!(credential_hint("slack auth.test: invalid_auth", 3).is_none());
        // 达阈值 + Slack 凭证错误码 → 升级,原文保留。
        let hint = credential_hint("slack auth.test: invalid_auth", CREDENTIAL_HINT_THRESHOLD)
            .expect("Slack 凭证错误达阈值应升级");
        assert!(hint.contains("invalid_auth"), "原始错误保留: {hint}");
        assert!(hint.contains("请检查渠道配置"), "提示文案: {hint}");
        // 非凭证 Slack 错误不误报。
        assert!(!looks_like_credential_error(
            "slack socket mode ping timeout"
        ));
    }

    // ── Task 14(2026-08-22)指纹解析测试 ───────────────────────────────
    /// brief Step 1:tw / ce 正路径 + 缺字段 / 垃圾输入 / 未知类型 fail closed。
    #[test]
    fn grant_decision_roundtrip_and_reject_garbage() {
        let tw = r#"{"t":"tw","tab":"tab9","agent":"kimi-code","pid":42,"d":"allow"}"#;
        match parse_grant_decision(tw) {
            Some(GrantDecision::TerminalWrite { tab_id, allow, .. }) => {
                assert_eq!(tab_id, "tab9");
                assert!(allow);
            }
            other => panic!("{other:?}"),
        }
        assert!(parse_grant_decision(r#"{"t":"tw","tab":"x"}"#).is_none()); // 缺字段
        assert!(parse_grant_decision("garbage").is_none());
        assert!(parse_grant_decision(r#"{"t":"evil","d":"allow"}"#).is_none()); // 未知类型
    }

    /// deny 决议与 ce 变体正路径(keys 数组逐元素必须是字符串)。
    #[test]
    fn grant_decision_deny_and_config_edit_variants() {
        let tw_deny = r#"{"t":"tw","tab":"t1","agent":"claude-code","pid":7,"d":"deny"}"#;
        assert_eq!(
            parse_grant_decision(tw_deny),
            Some(GrantDecision::TerminalWrite {
                tab_id: "t1".into(),
                agent_id: "claude-code".into(),
                pid: 7,
                allow: false,
            })
        );
        let ce = r#"{"t":"ce","conv":"c1","agent":"kimi-code","path":"/a/b.json","keys":["model","env"],"d":"allow"}"#;
        assert_eq!(
            parse_grant_decision(ce),
            Some(GrantDecision::ConfigEdit {
                conversation_id: "c1".into(),
                agent_id: "kimi-code".into(),
                keys: vec!["model".into(), "env".into()],
                allow: true,
            })
        );
    }

    /// key 顺序不保证(T12 重序列化):字段乱序 + 多余未知字段仍解析成功
    /// —— 这条锁死「JSON parse 而非字符串匹配」的主控裁决。
    #[test]
    fn grant_decision_tolerates_field_order_and_extra_keys() {
        let shuffled =
            r#"{"d":"allow","pid":42,"agent":"kimi-code","tab":"tab9","t":"tw","extra":1}"#;
        match parse_grant_decision(shuffled) {
            Some(GrantDecision::TerminalWrite {
                tab_id, pid, allow, ..
            }) => {
                assert_eq!((tab_id.as_str(), pid, allow), ("tab9", 42, true));
            }
            other => panic!("{other:?}"),
        }
    }

    /// 类型错误逐字段 fail closed:pid 字符串 / 浮点 / 超 i32 界、keys
    /// 非数组 / 含非字符串元素、d 未知值、ce 缺 path。
    #[test]
    fn grant_decision_rejects_wrong_field_types() {
        let base =
            |pid: &str| format!(r#"{{"t":"tw","tab":"t","agent":"a","pid":{pid},"d":"allow"}}"#);
        assert!(
            parse_grant_decision(&base(r#""42""#)).is_none(),
            "pid 字符串"
        );
        assert!(parse_grant_decision(&base("42.5")).is_none(), "pid 浮点");
        assert!(
            parse_grant_decision(&base("3000000000")).is_none(),
            "pid 超 i32 界"
        );
        assert!(
            parse_grant_decision(
                r#"{"t":"ce","conv":"c","agent":"a","path":"/p","keys":"model","d":"allow"}"#
            )
            .is_none(),
            "keys 非数组"
        );
        assert!(
            parse_grant_decision(
                r#"{"t":"ce","conv":"c","agent":"a","path":"/p","keys":["model",1],"d":"allow"}"#
            )
            .is_none(),
            "keys 含非字符串元素"
        );
        assert!(
            parse_grant_decision(r#"{"t":"ce","conv":"c","agent":"a","keys":[],"d":"allow"}"#)
                .is_none(),
            "ce 缺 path"
        );
        assert!(
            parse_grant_decision(r#"{"t":"tw","tab":"t","agent":"a","pid":1,"d":"maybe"}"#)
                .is_none(),
            "d 未知值"
        );
        assert!(
            parse_grant_decision(r#"{"t":"tw","tab":"t","agent":"a","pid":1}"#).is_none(),
            "缺 d"
        );
    }

    /// 2026-09-06 授权卡片 TTL:iat 提取 —— 正常提取 unix 秒;
    /// 旧格式(无 iat)/ 非 JSON / 非整数一律 None(调用方按过期处理)。
    /// 带 iat 的指纹仍能被 parse_grant_decision 解析(未知字段容忍)。
    #[test]
    fn grant_fingerprint_issued_at_extracts_or_none() {
        let fp = r#"{"t":"tw","tab":"t","agent":"a","pid":1,"d":"allow","iat":1780000000}"#;
        assert_eq!(grant_fingerprint_issued_at(fp), Some(1780000000));
        // parse_grant_decision 对带 iat 的新格式照常解析(向前兼容)。
        assert!(matches!(
            parse_grant_decision(fp),
            Some(GrantDecision::TerminalWrite { allow: true, .. })
        ));
        // 旧格式(无 iat)→ None。
        assert_eq!(
            grant_fingerprint_issued_at(r#"{"t":"tw","tab":"t","agent":"a","pid":1,"d":"allow"}"#),
            None
        );
        // 非 JSON / iat 非整数 → None。
        assert_eq!(grant_fingerprint_issued_at("garbage"), None);
        assert_eq!(
            grant_fingerprint_issued_at(r#"{"t":"tw","iat":"soon"}"#),
            None
        );
    }

    #[test]
    fn remote_grant_decision_roundtrip_and_rejects_missing_fields() {
        let rtw = r#"{"t":"tw","grant_id":"g-1","device_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","pane_id":"tab-2","agent_id":"claude-code","generation":"gen-9","d":"allow","iat":1780000000}"#;
        assert_eq!(
            parse_grant_decision(rtw),
            Some(GrantDecision::RemoteTerminalWrite {
                grant_id: "g-1".into(),
                device_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
                pane_id: "tab-2".into(),
                agent_id: "claude-code".into(),
                generation: "gen-9".into(),
                allow: true,
            })
        );
        // 缺少 generation 时 fail closed
        assert!(parse_grant_decision(
            r#"{"t":"tw","grant_id":"g-1","device_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","pane_id":"tab-2","agent_id":"claude-code","d":"deny"}"#
        )
        .is_none());
        // 空字符串 fail closed
        assert!(parse_grant_decision(
            r#"{"t":"tw","grant_id":" ","device_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","pane_id":"tab-2","agent_id":"claude-code","generation":"gen-9","d":"allow"}"#
        )
        .is_none());
        // 前后空白（禁止静默 trim 伪造）
        assert!(parse_grant_decision(
            r#"{"t":"tw","grant_id":" g-1","device_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","pane_id":"tab-2","agent_id":"claude-code","generation":"gen-9","d":"allow"}"#
        )
        .is_none());
        assert!(parse_grant_decision(
            r#"{"t":"tw","grant_id":"g-1","device_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","pane_id":"tab-2","agent_id":"claude-code","generation":"gen-9 ","d":"allow"}"#
        )
        .is_none());
        // 非法 pane_id / device_id / grant_id / generation
        assert!(parse_grant_decision(
            r#"{"t":"tw","grant_id":"g-1","device_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","pane_id":"../pane","agent_id":"claude-code","generation":"gen-9","d":"allow"}"#
        )
        .is_none());
        assert!(parse_grant_decision(
            r#"{"t":"tw","grant_id":"g/1","device_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","pane_id":"tab-2","agent_id":"claude-code","generation":"gen-9","d":"allow"}"#
        )
        .is_none());
        assert!(parse_grant_decision(
            r#"{"t":"tw","grant_id":"g-1","device_id":"bad dev","pane_id":"tab-2","agent_id":"claude-code","generation":"gen-9","d":"allow"}"#
        )
        .is_none());
        assert!(parse_grant_decision(
            r#"{"t":"tw","grant_id":"g-1","device_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","pane_id":"tab-2","agent_id":"claude-code","generation":"gen 9","d":"allow"}"#
        )
        .is_none());
        // AGY 不允许远程控制授权决策
        assert!(parse_grant_decision(
            r#"{"t":"tw","grant_id":"g-1","device_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","pane_id":"tab-2","agent_id":"antigravity-cli","generation":"gen-9","d":"allow"}"#
        )
        .is_none());
        // 混合字段伪造（含 generation 或 pane_id 但缺 grant_id）不得回退至本机 "tw"
        assert!(parse_grant_decision(
            r#"{"t":"tw","tab":"tab-1","agent":"claude-code","pid":123,"generation":"gen-9","d":"allow"}"#
        )
        .is_none());
        assert!(parse_grant_decision(
            r#"{"t":"tw","tab":"tab-1","agent":"claude-code","pid":123,"pane_id":"tab-2","d":"allow"}"#
        )
        .is_none());
    }
}
