//! IM 渠道出站抽象(spec: docs/superpowers/specs/2026-08-21-im-channels-design.md)。
//!
//! `OutboundUpdate` 是推送给 IM 平台的消息单元,`ChannelTransport`
//! 是平台侧的发送抽象——飞书 / 企业微信各自实现一个 transport,
//! 上层(`events_sink`)只面向本 trait,不感知具体平台。
//!
//! **代次(generation)防护(final review F1)**:`TaggedUpdate` 在
//! `OutboundUpdate` 外包一层 turn 代次。signal-prev 取消旧 turn 后
//! 两 turn 短暂重叠是常态路径(旧 writer 的节流窗口内仍有残余
//! Delta),transport 实现必须以 `(chat_id, generation)` 为准:Start
//! 登记新代次,代次不符的后续更新直接忽略,防旧 turn 残余写进新
//! turn 的出站上下文。代次由 [`next_generation`] 进程级单调分配。

use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;

/// 进程级代次计数器:1 起步单调递增。0 保留给「尚未有任何活跃
/// turn」的初始态(wecom 回调帧登记 req_id 时用)。
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// 分配下一个 turn 代次(进程内单调递增)。每轮 IM turn(`run_im_turn`)
/// 调一次,同一轮的 Start / Delta / Finish / Error 共用该值。
pub fn next_generation() -> u64 {
    NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
}

/// 推送给 IM 平台的一条出站更新。
///
/// 语义约定:
/// - `Start`:一轮回复开始(调用方可据此发「思考中…」占位或创建
///   待编辑的消息)。由上层接线(Task 4/5)负责发送,sink 不产生。
/// - `Delta(String)`:正文增量。节流合并后的文本片段,按序拼接
///   即为已推送前缀。
/// - `ToolStatus(String)`:工具状态行。2026-09-11 起只用于**失败/被
///   拦截**的提示(如 "⚠️ run_shell 被安全策略拦截")与入站截断提示;
///   工具调用开始/成功不再逐条上屏(旧行为每回合最多 12 条
///   "🔧 run_shell" 堆在答案卡片下方)。
/// - `Finish(String)`:正常收尾,载荷是**累计全部 TextDelta** 的
///   完整正文(IM 平台通常用它做消息终态编辑)。
/// - `Interrupted(String)`:被打断的收尾(2026-09-05 review:abort
///   路径此前映射成普通 Finish,被 signal-prev 取消的旧 turn 会把
///   占位卡刷成「假装正常完成」或留下永久「思考中…」死卡)。载荷
///   同样是累计全文(可能为空)—— transport 据此把卡片/流式消息
///   收尾成「已中断」语义,空载荷时给一句简短说明,绝不留中间态。
/// - `Error(String)`:异常收尾,载荷是人类可读的错误信息。
/// - `UserEcho(String)`:桌面用户输入的镜像回显(2026-08-22 镜像
///   对齐):桌面用户输入提交后同步回显到 IM,飞书侧以「你:」
///   前缀文本单独发一条,与 turn 的流式回复互不干扰。
/// - `GrantRequest{title,detail,fingerprint}`:授权请求卡片
///   (2026-08-22 P2)。title 是类型码("tw" / "ce",locale 文案由
///   transport 渲染层拼),detail 是裸数据串,fingerprint 是按钮
///   value 的 JSON 字符串,回调(Task 14)按它路由:
///   `{"t":"tw","tab":..,"agent":..,"pid":..}` → terminal_write;
///   `{"t":"ce","conv":..,"agent":..,"path":..,"keys":[..]}` → config edit。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutboundUpdate {
    Start,
    Delta(String),
    ToolStatus(String),
    Finish(String),
    /// 被打断的收尾(abort / signal-prev):载荷是已推送的累计全文
    /// (可能为空)。语义见模块头注释。
    Interrupted(String),
    Error(String),
    /// LLM 回合异常收尾但上游没给任何错误详情(2026-09-07,review
    /// round-4 I-5):与 `Error(String)` 分设变体是因为没有详情可携带
    /// —— 语义在类型层,locale 文案由 transport 渲染(与 `Interrupted`
    /// 的 interrupted_marker、`GrantRequest.title` 类型码同一惯例),
    /// sink 不拼用户可见字符串(WRITER_PANIC_TEXT 的中文默认先例只
    /// 适用于 writer 应急兜底,不适用于正常卡片/流式通道)。
    ErrorNoDetail,
    /// 桌面用户输入的镜像回显(2026-08-22):飞书侧以「你:」前缀文本单独发一条。
    UserEcho(String),
    /// 授权请求(2026-08-22 P2):飞书侧渲染成带「批准/拒绝」按钮的
    /// 交互卡片;按钮 value = fingerprint JSON + `"d":"allow"/"deny"`。
    GrantRequest {
        title: String,
        detail: String,
        fingerprint: String,
    },
}

/// 带 turn 代次的出站更新([`ChannelTransport::send_update`] 的实参)。
///
/// transport 收到后先比对 `(chat_id, generation)` 再落地:Start 无条件
/// 登记新代次;其余更新代次与当前不符时**静默忽略**(返回 Ok)——
/// 典型场景是 signal-prev 之后旧 turn writer 残余的 Delta/Error 试图
/// 写进新 turn 的流式上下文(final review F1)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaggedUpdate {
    pub generation: u64,
    pub update: OutboundUpdate,
}

impl TaggedUpdate {
    /// 便捷构造:给一条更新打上当前代次。
    pub fn new(generation: u64, update: OutboundUpdate) -> Self {
        Self { generation, update }
    }
}

/// IM 平台出站传输抽象。实现方负责把一条带代次的更新投递到对应
/// chat(飞书 / 企业微信的 HTTP API 等),失败以 `Err(String)` 返回,
/// 不 panic —— writer task 会吞掉错误继续处理后续事件。代次守卫
/// (过期更新忽略)由实现方负责,约定见 [`TaggedUpdate`]。
#[async_trait]
pub trait ChannelTransport: Send + Sync + 'static {
    async fn send_update(&self, chat_id: &str, update: &TaggedUpdate) -> Result<(), String>;
    /// 即发即弃文本推送(迁移通知 / 主动通知 / 卡片确认)。不经过
    /// turn 代次与流式卡片状态机,失败只影响本条消息。
    async fn push_text(&self, chat_id: &str, text: &str) -> Result<(), String>;
    /// 授权卡片决议后的原地收尾(2026-09-06,T13 遗留):把
    /// `message_id` 指定的授权卡片原地改写成「已批准/已拒绝」终态
    /// (按钮消失,防重复点击)。不支持卡片的渠道(wecom)用默认
    /// no-op;失败由调用方记日志,不影响决议主链路。
    async fn resolve_card_action(
        &self,
        _chat_id: &str,
        _message_id: &str,
        _resolved_text: &str,
    ) -> Result<(), String> {
        Ok(())
    }

    /// 发送授权请求卡片并在渠道支持时返回平台 `message_id`（如飞书返回
    /// `Ok(Some(message_id))` 供后续原地 PATCH 收尾；不支持回执的渠道沿用默认实现
    /// 转发到 `send_update` 并返回 `Ok(None)`）。
    async fn send_grant_card(
        &self,
        chat_id: &str,
        generation: u64,
        title: &str,
        detail: &str,
        fingerprint: &str,
    ) -> Result<Option<String>, String> {
        let upd = TaggedUpdate::new(
            generation,
            OutboundUpdate::GrantRequest {
                title: title.to_owned(),
                detail: detail.to_owned(),
                fingerprint: fingerprint.to_owned(),
            },
        );
        self.send_update(chat_id, &upd).await?;
        Ok(None)
    }
}

/// 惰性 Start 包装(2026-09-29 复审 #1,spec §4.1):host 自动回合
/// (静默协议 P0)的出站不再 upfront 发 Start 占位卡 —— 确认静默的
/// 回合零出站消息。此前 Start 在 turn 开始时无条件直发,静默回合
/// (零 text_delta)收尾时占位卡被 PATCH 成「(本次回复为空)」,
/// 每个静默回合一张卡,IM 侧刷屏只是换了个文案。
///
/// 语义:首个「需要卡片上下文」的更新(Delta / 非空 Finish / 非空
/// Interrupted / Error / ErrorNoDetail)到达时,先以本 turn 代次补发
/// Start 再转发;空载荷的 Finish / Interrupted 且卡片从未建立 →
/// 直接丢弃(静默回合零出站);Error / ErrorNoDetail 必须触发 Start —
/// 静默吞掉错误会掩盖真实失败(复审 #1 决议:出错要浮出)。
///
/// 2026-09-29 复审第二轮修正:
/// - #3:ToolStatus **并非**三个 transport 都是即发即弃 —— feishu /
///   wecom 直发纯文本,但 Slack 把它渲染进在途卡片的状态行
///   (slack.rs 读写卡片 ctx,无卡即 no-op)。因此卡片建立前到达的
///   ToolStatus 暂存至多一条,补发 Start 成功后随 flush 转发;回合
///   结束仍无 Start(静默回合)则丢弃 —— host 回合的工具状态行是
///   诊断信息,丢了可接受(注释留痕)。UserEcho / GrantRequest 三家
///   都是即发即弃独立消息,维持不触发 Start。
/// - #2:补发 Start 失败(网络)时,原更新转发给 transport 只会被代次
///   守卫丢弃(无 ctx),整轮内容凭空消失 —— 而 must_reply 回合的存在
///   意义就是用户必须看到答复。故 Start 失败后置 start_failed:触发
///   更新与后续更新中的终态内容(非空 Finish / Interrupted / Error /
///   ErrorNoDetail)改走 push_text 纯文本兜底(对齐旧 upfront Start
///   失败的兜底语义);Delta 仍丢弃(孤立中段增量没有卡片上下文只是
///   噪音,终态会带全文 —— events_sink 的 Finish/Interrupted 载荷是
///   累计全文,兜底文本因此是完整答复,不是残片)。兜底文本无法
///   locale 化(本包装不持有 locale,与 transport 渲染层不同),统一
///   中英并排短句,注释留痕。
/// - #9:显式 Start 到达时用 swap 去重 —— 首个照常转发,重复 Start
///   直接丢弃(此前重复 Start 会把同代次 ctx 顶掉再建一张卡)。
///   2026-09-29 复审第四轮(#6):显式 Start 失败同样置 start_failed,
///   后续更新走与惰性路径相同的 push_text 兜底 / 丢弃语义。
///
/// 注意:本包装只用于 host 回合的出站(inbound.rs run_im_turn 与
/// channel_tauri.rs build_mirror_sink);真实用户消息回合维持
/// upfront Start 不变(其 Start 失败的 push_text 兜底在 inbound.rs,
/// 不经过本包装)。
pub struct LazyStartTransport {
    inner: std::sync::Arc<dyn ChannelTransport>,
    /// 本 turn 的代次:补发的 Start 与后续更新必须同代次,否则被
    /// transport 的代次守卫丢弃。
    generation: u64,
    started: std::sync::atomic::AtomicBool,
    /// 复审第二轮 #2:补发的 Start 已失败 —— 卡片永远不会建立,后续
    /// 更新一律走 push_text 兜底 / 丢弃,不再转发给 transport 的代次
    /// 守卫空转。
    start_failed: std::sync::atomic::AtomicBool,
    /// 复审第二轮 #3:卡片建立前到达的 ToolStatus 暂存槽(至多一条,
    /// 后来的覆盖丢弃 —— 状态行是瞬态诊断,最新一条即足够)。
    pending_status: std::sync::Mutex<Option<String>>,
}

impl LazyStartTransport {
    pub fn new(inner: std::sync::Arc<dyn ChannelTransport>, generation: u64) -> Self {
        Self {
            inner,
            generation,
            started: std::sync::atomic::AtomicBool::new(false),
            start_failed: std::sync::atomic::AtomicBool::new(false),
            pending_status: std::sync::Mutex::new(None),
        }
    }

    /// 该更新是否需要卡片上下文(触发惰性 Start)。空 Finish /
    /// Interrupted 不算 —— 它们是静默回合的收尾,卡片未建时直接丢。
    fn needs_card(update: &OutboundUpdate) -> bool {
        match update {
            OutboundUpdate::Delta(_) => true,
            OutboundUpdate::Finish(full) | OutboundUpdate::Interrupted(full) => !full.is_empty(),
            OutboundUpdate::Error(_) | OutboundUpdate::ErrorNoDetail => true,
            // Start 显式到达时只登记不补发(调用方不会再发,防御);
            // ToolStatus(暂存,见 #3)/ UserEcho / GrantRequest 不触发。
            OutboundUpdate::Start
            | OutboundUpdate::ToolStatus(_)
            | OutboundUpdate::UserEcho(_)
            | OutboundUpdate::GrantRequest { .. } => false,
        }
    }

    /// 复审第二轮 #2:Start 失败后的 push_text 兜底。终态载荷(events_sink
    /// 契约:Finish / Interrupted 的载荷是累计全文)直接推出;Error 带
    /// 错误提示;ErrorNoDetail 无载荷,给中英并排的通用收尾短句(本包装
    /// 不持有 locale,无法按渠道 locale 渲染,注释留痕)。Delta 返回
    /// None —— 孤立增量不兜底(噪音),等终态带全文。
    fn fallback_text(update: &OutboundUpdate) -> Option<String> {
        match update {
            OutboundUpdate::Finish(full) if !full.is_empty() => Some(full.clone()),
            OutboundUpdate::Interrupted(full) if !full.is_empty() => {
                Some(format!("{full}\n(已中断 / interrupted)"))
            }
            OutboundUpdate::Error(err) => Some(format!("⚠️ 本轮回复出错 / turn failed\n\n{err}")),
            OutboundUpdate::ErrorNoDetail => Some(
                "⚠️ 本轮出错,已结束 —— 请重试。/ This turn failed and has ended — please retry."
                    .to_string(),
            ),
            _ => None,
        }
    }

    /// Start 已失败时的更新处置:有兜底文本的终态走 push_text,其余
    /// (Delta / 空收尾)丢弃。push_text 失败原样上抛(writer 会记
    /// 投递失败日志)。
    async fn forward_after_start_failure(
        &self,
        chat_id: &str,
        update: &OutboundUpdate,
    ) -> Result<(), String> {
        match Self::fallback_text(update) {
            Some(text) => self.inner.push_text(chat_id, &text).await,
            None => Ok(()),
        }
    }

    /// Start(补发或显式)成功后,把暂存的 ToolStatus 按序补发一条
    /// (#3,失败只记日志 —— 状态行是诊断信息,不阻断正文)。
    /// 2026-09-29 复审第三轮 #4:显式 Start 路径同样调用 —— 此前暂存
    /// 的状态行只在惰性补发路径 flush,显式 Start 路径会滞留丢弃
    /// (休眠缺口,真实调用方不向包装发显式 Start,防御分支先行修复)。
    async fn flush_pending_status(&self, chat_id: &str) {
        let pending = self.pending_status.lock().unwrap().take();
        if let Some(line) = pending {
            if let Err(e) = self
                .inner
                .send_update(
                    chat_id,
                    &TaggedUpdate::new(self.generation, OutboundUpdate::ToolStatus(line)),
                )
                .await
            {
                super::log_channel_warn(
                    "lazy_status_flush_failed",
                    "lazy_status_flush_failed",
                    serde_json::json!({
                        "chat_id": chat_id,
                        "generation": self.generation,
                        "error": e,
                    }),
                )
                .await;
            }
        }
    }
}

#[async_trait]
impl ChannelTransport for LazyStartTransport {
    async fn send_update(&self, chat_id: &str, update: &TaggedUpdate) -> Result<(), String> {
        use std::sync::atomic::Ordering;
        // #9:显式 Start 防御分支 —— 首个照常转发并登记,重复 Start 直接
        // 丢弃(此前会把同代次 ctx 顶掉再建一张卡)。成功后同样 flush
        // 暂存的 ToolStatus(复审第三轮 #4,与惰性补发路径同序:Start →
        // flush → 返回;flush 失败只记日志,不影响 Start 的结果)。
        if matches!(update.update, OutboundUpdate::Start) {
            if !self.started.swap(true, Ordering::AcqRel) {
                let start_result = self.inner.send_update(chat_id, update).await;
                if start_result.is_ok() {
                    self.flush_pending_status(chat_id).await;
                } else {
                    // 2026-09-29 复审第四轮(#6):显式 Start 失败同样置
                    // start_failed —— 与惰性补发路径同语义,否则后续
                    // needs-card 更新会被转发进代次守卫空洞(无 ctx 丢弃),
                    // 整轮内容凭空消失而不走 push_text 兜底。防御分支
                    // (真实调用方不向包装发显式 Start),先行修复。
                    self.start_failed.store(true, Ordering::Release);
                }
                return start_result;
            }
            return Ok(());
        }
        // #3:卡片未建时的 ToolStatus 暂存(至多一条),不触发 Start;
        // 已建卡后照常转发(Slack 渲染进卡片状态行,feishu/wecom 直发)。
        if let OutboundUpdate::ToolStatus(line) = &update.update {
            if !self.started.load(Ordering::Acquire) {
                *self.pending_status.lock().unwrap() = Some(line.clone());
                return Ok(());
            }
            return self.inner.send_update(chat_id, update).await;
        }
        if !Self::needs_card(&update.update) {
            // 空收尾 + 卡片未建 = 静默回合:零出站。空收尾 + 卡片已建
            // (先出了 ToolStatus 之外的卡片内容)仍转发,由 transport
            // 收尾既有卡片(语义与未包装一致)。Start 已失败时卡片永远
            // 不会建立,空收尾同样丢弃(没有可收尾的对象)。
            let empty_finish = matches!(
                &update.update,
                OutboundUpdate::Finish(f) | OutboundUpdate::Interrupted(f) if f.is_empty()
            );
            if empty_finish
                && (!self.started.load(Ordering::Acquire)
                    || self.start_failed.load(Ordering::Acquire))
            {
                return Ok(());
            }
            return self.inner.send_update(chat_id, update).await;
        }
        if self.start_failed.load(Ordering::Acquire) {
            // #2:Start 已失败 —— 转发只会被代次守卫丢弃,直接走兜底。
            return self
                .forward_after_start_failure(chat_id, &update.update)
                .await;
        }
        if !self.started.swap(true, Ordering::AcqRel) {
            // 补发 Start(同代次)。成功:把暂存的 ToolStatus 按序补上
            // (#3,失败只记日志 —— 状态行是诊断信息,不阻断正文)。
            // 失败(#2):记日志 + 置 start_failed,触发更新走 push_text
            // 兜底 —— 不再转发进代次守卫的空洞(旧行为整轮静默丢失,
            // 而 must_reply 回合的答复是用户必须看到的)。
            let start_result = self
                .inner
                .send_update(
                    chat_id,
                    &TaggedUpdate::new(self.generation, OutboundUpdate::Start),
                )
                .await;
            match start_result {
                Ok(()) => {
                    // 复审第三轮 #4:flush 逻辑与显式 Start 路径共用
                    // `flush_pending_status`。
                    self.flush_pending_status(chat_id).await;
                }
                Err(e) => {
                    self.start_failed.store(true, Ordering::Release);
                    super::log_channel_warn(
                        "lazy_start_failed",
                        "lazy_start_failed",
                        serde_json::json!({
                            "chat_id": chat_id,
                            "generation": self.generation,
                            "error": e,
                        }),
                    )
                    .await;
                    return self
                        .forward_after_start_failure(chat_id, &update.update)
                        .await;
                }
            }
        }
        self.inner.send_update(chat_id, update).await
    }

    async fn push_text(&self, chat_id: &str, text: &str) -> Result<(), String> {
        self.inner.push_text(chat_id, text).await
    }

    async fn resolve_card_action(
        &self,
        chat_id: &str,
        message_id: &str,
        resolved_text: &str,
    ) -> Result<(), String> {
        self.inner
            .resolve_card_action(chat_id, message_id, resolved_text)
            .await
    }

    async fn send_grant_card(
        &self,
        chat_id: &str,
        generation: u64,
        title: &str,
        detail: &str,
        fingerprint: &str,
    ) -> Result<Option<String>, String> {
        // GrantRequest 不触发惰性 Start，直接透传给内层以保留平台 message_id 回执。
        self.inner
            .send_grant_card(chat_id, generation, title, detail, fingerprint)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// OutboundUpdate 是跨模块的契约类型,锁死变体集合与携带语义。
    #[test]
    fn outbound_update_variants_carry_expected_payloads() {
        assert_eq!(OutboundUpdate::Start, OutboundUpdate::Start);
        assert_eq!(
            OutboundUpdate::Delta("hi".into()),
            OutboundUpdate::Delta("hi".into())
        );
        assert_eq!(
            OutboundUpdate::ToolStatus("🔧 run_shell".into()),
            OutboundUpdate::ToolStatus("🔧 run_shell".into())
        );
        assert_eq!(
            OutboundUpdate::Finish("done".into()),
            OutboundUpdate::Finish("done".into())
        );
        assert_eq!(
            OutboundUpdate::Interrupted("半截".into()),
            OutboundUpdate::Interrupted("半截".into())
        );
        assert_eq!(
            OutboundUpdate::Error("boom".into()),
            OutboundUpdate::Error("boom".into())
        );
        assert_eq!(
            OutboundUpdate::UserEcho("帮我看下 tab".into()),
            OutboundUpdate::UserEcho("帮我看下 tab".into())
        );
        assert_eq!(
            OutboundUpdate::GrantRequest {
                title: "tw".into(),
                detail: "tab=tab9".into(),
                fingerprint: r#"{"t":"tw"}"#.into(),
            },
            OutboundUpdate::GrantRequest {
                title: "tw".into(),
                detail: "tab=tab9".into(),
                fingerprint: r#"{"t":"tw"}"#.into(),
            }
        );
    }

    /// 代次分配单调递增且不与保留值 0 重叠(F1 契约)。
    #[test]
    fn next_generation_is_monotonic_and_nonzero() {
        let a = next_generation();
        let b = next_generation();
        assert!(a >= 1, "generation 从 1 起步,0 保留给初始态");
        assert!(b > a, "代次必须严格单调递增: {a} → {b}");
    }

    /// TaggedUpdate::new 携带的字段逐字对应(契约类型锁死)。
    #[test]
    fn tagged_update_wraps_update_with_generation() {
        let t = TaggedUpdate::new(7, OutboundUpdate::Finish("done".into()));
        assert_eq!(t.generation, 7);
        assert_eq!(t.update, OutboundUpdate::Finish("done".into()));
    }

    // ─── 2026-09-29 复审 #1:LazyStartTransport(host 回合惰性 Start)──────

    /// HOME 重定向守卫(复审第二轮 #2):Start 失败路径会经
    /// log_channel_warn 落 warn 级 app_log(写真实 ~/.kaya/logs)——
    /// 命中该路径的测试用共享 HOME_ENV_LOCK 串行化 + 重定向到
    /// tempdir,不污染开发机真实日志(与 inbound.rs TestHomeGuard
    /// 同款,锁跨模块共享)。Drop 恢复,panic 展开也不泄漏。
    struct HomeGuard {
        previous_home: Option<String>,
        previous_userprofile: Option<String>,
    }

    impl HomeGuard {
        fn redirect() -> (Self, tempfile::TempDir) {
            let tmp = tempfile::tempdir().unwrap();
            let g = Self {
                previous_home: std::env::var("HOME").ok(),
                previous_userprofile: std::env::var("USERPROFILE").ok(),
            };
            // Windows 上 get_home_dir 是 USERPROFILE 优先,双钉。
            std::env::set_var("HOME", tmp.path());
            std::env::set_var("USERPROFILE", tmp.path());
            (g, tmp)
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            match &self.previous_home {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            match &self.previous_userprofile {
                Some(v) => std::env::set_var("USERPROFILE", v),
                None => std::env::remove_var("USERPROFILE"),
            }
        }
    }

    /// 记录型 mock transport:按序记录全部 send_update / push_text。
    #[derive(Default)]
    struct RecordingTransport {
        updates: std::sync::Mutex<Vec<OutboundUpdate>>,
        texts: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl ChannelTransport for RecordingTransport {
        async fn send_update(&self, _chat_id: &str, update: &TaggedUpdate) -> Result<(), String> {
            self.updates.lock().unwrap().push(update.update.clone());
            Ok(())
        }
        async fn push_text(&self, _chat_id: &str, text: &str) -> Result<(), String> {
            self.texts.lock().unwrap().push(text.to_string());
            Ok(())
        }
    }

    fn lazy_pair() -> (LazyStartTransport, std::sync::Arc<RecordingTransport>, u64) {
        let inner = std::sync::Arc::new(RecordingTransport::default());
        let gen = 42;
        (LazyStartTransport::new(inner.clone(), gen), inner, gen)
    }

    #[tokio::test]
    async fn lazy_start_silent_turn_sends_nothing() {
        // 静默 host 回合:只有空 Finish 收尾(零 text_delta)→ 零出站,
        // 一张「(本次回复为空)」卡都不留。
        let (lazy, inner, gen) = lazy_pair();
        lazy.send_update(
            "c1",
            &TaggedUpdate::new(gen, OutboundUpdate::Finish(String::new())),
        )
        .await
        .unwrap();
        lazy.send_update(
            "c1",
            &TaggedUpdate::new(gen, OutboundUpdate::Interrupted(String::new())),
        )
        .await
        .unwrap();
        assert!(
            inner.updates.lock().unwrap().is_empty(),
            "静默回合不得有任何出站更新: {:?}",
            inner.updates.lock().unwrap()
        );
        assert!(inner.texts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn lazy_start_first_delta_injects_start_with_same_generation() {
        // 有内容的 host 回合:首个 Delta 前补发 Start(同代次),
        // 后续更新原样转发,顺序 Start → Delta → Finish。
        let (lazy, inner, gen) = lazy_pair();
        lazy.send_update(
            "c1",
            &TaggedUpdate::new(gen, OutboundUpdate::Delta("你".into())),
        )
        .await
        .unwrap();
        lazy.send_update(
            "c1",
            &TaggedUpdate::new(gen, OutboundUpdate::Delta("好".into())),
        )
        .await
        .unwrap();
        lazy.send_update(
            "c1",
            &TaggedUpdate::new(gen, OutboundUpdate::Finish("你好".into())),
        )
        .await
        .unwrap();
        let got = inner.updates.lock().unwrap().clone();
        assert_eq!(
            got,
            vec![
                OutboundUpdate::Start,
                OutboundUpdate::Delta("你".into()),
                OutboundUpdate::Delta("好".into()),
                OutboundUpdate::Finish("你好".into()),
            ]
        );
    }

    #[tokio::test]
    async fn lazy_start_empty_finish_after_started_card_is_forwarded() {
        // 卡片已建(有 Delta)后空 Finish 照常转发 —— transport 要收尾
        // 既有占位卡,语义与未包装一致。
        let (lazy, inner, gen) = lazy_pair();
        lazy.send_update(
            "c1",
            &TaggedUpdate::new(gen, OutboundUpdate::Delta("hi".into())),
        )
        .await
        .unwrap();
        lazy.send_update(
            "c1",
            &TaggedUpdate::new(gen, OutboundUpdate::Finish(String::new())),
        )
        .await
        .unwrap();
        let got = inner.updates.lock().unwrap().clone();
        assert_eq!(
            got,
            vec![
                OutboundUpdate::Start,
                OutboundUpdate::Delta("hi".into()),
                OutboundUpdate::Finish(String::new()),
            ]
        );
    }

    #[tokio::test]
    async fn lazy_start_error_on_never_started_card_still_surfaces() {
        // 出错必须浮出(复审 #1 决议):Error / ErrorNoDetail 在卡片
        // 从未建立时补发 Start 再转发,不静默吞掉真实失败。
        let (lazy, inner, gen) = lazy_pair();
        lazy.send_update(
            "c1",
            &TaggedUpdate::new(gen, OutboundUpdate::Error("boom".into())),
        )
        .await
        .unwrap();
        let got = inner.updates.lock().unwrap().clone();
        assert_eq!(
            got,
            vec![OutboundUpdate::Start, OutboundUpdate::Error("boom".into())]
        );
    }

    #[tokio::test]
    async fn lazy_start_toolstatus_echo_grant_do_not_trigger_start() {
        // 即发即弃类更新不触发 Start;随后的空 Finish 仍按静默回合丢弃。
        // 2026-09-29 复审第二轮 #3:ToolStatus 改语义 —— Slack 把它渲染进
        // 在途卡片状态行(无卡即 no-op),故卡片建立前不再直发,而是暂存
        // (至多一条);回合无 Start 结束则丢弃(host 回合的状态行是诊断
        // 信息,可接受损失)。UserEcho / GrantRequest 三家都是即发即弃
        // 独立消息,维持直发。
        let (lazy, inner, gen) = lazy_pair();
        for u in [
            OutboundUpdate::ToolStatus("输入过长已截断".into()),
            OutboundUpdate::UserEcho("原文".into()),
            OutboundUpdate::GrantRequest {
                title: "tw".into(),
                detail: "d".into(),
                fingerprint: "{}".into(),
            },
        ] {
            lazy.send_update("c1", &TaggedUpdate::new(gen, u))
                .await
                .unwrap();
        }
        lazy.send_update(
            "c1",
            &TaggedUpdate::new(gen, OutboundUpdate::Finish(String::new())),
        )
        .await
        .unwrap();
        let got = inner.updates.lock().unwrap().clone();
        assert!(
            !got.contains(&OutboundUpdate::Start),
            "即发即弃/暂存更新不得触发惰性 Start: {got:?}"
        );
        assert_eq!(
            got.len(),
            2,
            "UserEcho / GrantRequest 照常直发,ToolStatus 暂存不外发: {got:?}"
        );
    }

    // ─── 2026-09-29 复审第二轮 #2/#3/#9 ────────────────────────────────────

    /// Start 发送必失败的 transport(其余照常记录)。
    struct StartFailTransport {
        inner: std::sync::Arc<RecordingTransport>,
    }

    #[async_trait]
    impl ChannelTransport for StartFailTransport {
        async fn send_update(&self, chat_id: &str, update: &TaggedUpdate) -> Result<(), String> {
            if matches!(update.update, OutboundUpdate::Start) {
                return Err("mock 卡片创建失败".into());
            }
            self.inner.send_update(chat_id, update).await
        }
        async fn push_text(&self, chat_id: &str, text: &str) -> Result<(), String> {
            self.inner.push_text(chat_id, text).await
        }
    }

    fn failing_pair() -> (LazyStartTransport, std::sync::Arc<RecordingTransport>) {
        let inner = std::sync::Arc::new(RecordingTransport::default());
        let lazy = LazyStartTransport::new(
            std::sync::Arc::new(StartFailTransport {
                inner: inner.clone(),
            }),
            42,
        );
        (lazy, inner)
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // HOME_ENV_LOCK 跨 await 持有是刻意的(process-global env 串行化)
    async fn lazy_start_failure_falls_back_to_push_text_on_finish() {
        // (#2)补发 Start 失败:触发更新是非空 Finish(终态载荷 = 累计
        // 全文,events_sink 契约)→ push_text 兜底推出完整答复,不再
        // 转发进代次守卫的空洞(旧行为 = 整轮静默丢失)。
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let (_home, _tmp) = HomeGuard::redirect();
        let (lazy, inner) = failing_pair();
        lazy.send_update(
            "c1",
            &TaggedUpdate::new(42, OutboundUpdate::Finish("完整答复".into())),
        )
        .await
        .unwrap();
        assert!(
            inner.updates.lock().unwrap().is_empty(),
            "Start 失败后不得再转发卡片更新: {:?}",
            inner.updates.lock().unwrap()
        );
        assert_eq!(
            inner.texts.lock().unwrap().as_slice(),
            &["完整答复".to_string()],
            "非空 Finish 必须走 push_text 兜底"
        );
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // 同上:HOME 重定向串行化
    async fn lazy_start_failure_on_delta_then_finish_pushes_full_text() {
        // (#2 关键序列)Start 在 Delta 上失败:该 Delta 丢弃(孤立中段
        // 增量是噪音),started 保持 true;后续 Delta 不再触发 Start;
        // 非空 Finish 到达时仍走 push_text 兜底 —— 载荷是累计全文,
        // 用户拿到完整答复而非残片。
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let (_home, _tmp) = HomeGuard::redirect();
        let (lazy, inner) = failing_pair();
        lazy.send_update(
            "c1",
            &TaggedUpdate::new(42, OutboundUpdate::Delta("片".into())),
        )
        .await
        .unwrap();
        lazy.send_update(
            "c1",
            &TaggedUpdate::new(42, OutboundUpdate::Delta("段".into())),
        )
        .await
        .unwrap();
        lazy.send_update(
            "c1",
            &TaggedUpdate::new(42, OutboundUpdate::Finish("片段(累计全文)".into())),
        )
        .await
        .unwrap();
        assert!(
            inner.updates.lock().unwrap().is_empty(),
            "Start 失败后 Delta / Finish 不得再进卡片通道: {:?}",
            inner.updates.lock().unwrap()
        );
        assert_eq!(
            inner.texts.lock().unwrap().as_slice(),
            &["片段(累计全文)".to_string()],
            "Start 失败后的非空 Finish 必须兜底出全文"
        );
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // 同上:HOME 重定向串行化
    async fn lazy_start_failure_error_still_surfaces_via_push_text() {
        // (#2)Error / ErrorNoDetail 在 Start 失败时同样兜底浮出(复审
        // #1「出错要浮出」决议不因卡片故障反转)。
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let (_home, _tmp) = HomeGuard::redirect();
        let (lazy, inner) = failing_pair();
        lazy.send_update(
            "c1",
            &TaggedUpdate::new(42, OutboundUpdate::Error("boom".into())),
        )
        .await
        .unwrap();
        let texts = inner.texts.lock().unwrap().clone();
        assert_eq!(texts.len(), 1, "Error 必须兜底浮出: {texts:?}");
        assert!(texts[0].contains("boom"), "兜底文本带错误提示: {texts:?}");
        assert!(inner.updates.lock().unwrap().is_empty());
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // 同上:HOME 重定向串行化
    async fn lazy_start_failure_with_only_deltas_sends_nothing() {
        // (#2 反向用例)Start 失败 + 只有 Delta + 空 Finish(静默回合
        // 遇网络故障):零出站,不 panic、不补发半成品。
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let (_home, _tmp) = HomeGuard::redirect();
        let (lazy, inner) = failing_pair();
        lazy.send_update(
            "c1",
            &TaggedUpdate::new(42, OutboundUpdate::Delta("x".into())),
        )
        .await
        .unwrap();
        lazy.send_update(
            "c1",
            &TaggedUpdate::new(42, OutboundUpdate::Finish(String::new())),
        )
        .await
        .unwrap();
        assert!(inner.updates.lock().unwrap().is_empty());
        assert!(inner.texts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn lazy_start_buffers_one_toolstatus_and_flushes_after_start() {
        // (#3)卡片建立前的 ToolStatus 暂存(不直发 —— Slack 无卡即
        // no-op);首个 Delta 触发补发 Start 成功后,暂存的状态行按序
        // 补在 Start 与 Delta 之间。暂存至多一条,后来的覆盖。
        let (lazy, inner, gen) = lazy_pair();
        lazy.send_update(
            "c1",
            &TaggedUpdate::new(gen, OutboundUpdate::ToolStatus("旧状态".into())),
        )
        .await
        .unwrap();
        lazy.send_update(
            "c1",
            &TaggedUpdate::new(gen, OutboundUpdate::ToolStatus("新状态".into())),
        )
        .await
        .unwrap();
        lazy.send_update(
            "c1",
            &TaggedUpdate::new(gen, OutboundUpdate::Delta("正文".into())),
        )
        .await
        .unwrap();
        let got = inner.updates.lock().unwrap().clone();
        assert_eq!(
            got,
            vec![
                OutboundUpdate::Start,
                OutboundUpdate::ToolStatus("新状态".into()),
                OutboundUpdate::Delta("正文".into()),
            ],
            "暂存的 ToolStatus 必须在 Start 成功后按序 flush(旧条被覆盖)"
        );
    }

    #[tokio::test]
    async fn lazy_start_duplicate_explicit_start_is_dropped() {
        // (#9)显式 Start 防御分支:首个照常转发并登记,重复 Start
        // 直接丢弃(此前会把同代次 ctx 顶掉再建一张卡)。
        let (lazy, inner, gen) = lazy_pair();
        for _ in 0..2 {
            lazy.send_update("c1", &TaggedUpdate::new(gen, OutboundUpdate::Start))
                .await
                .unwrap();
        }
        let got = inner.updates.lock().unwrap().clone();
        assert_eq!(
            got,
            vec![OutboundUpdate::Start],
            "重复显式 Start 必须去重: {got:?}"
        );
    }

    #[tokio::test]
    async fn explicit_start_failure_sets_start_failed_and_falls_back() {
        // (2026-09-29 复审第四轮 #6)显式 Start 失败也置 start_failed:
        // 后续 needs-card 更新走 push_text 兜底而非转发进代次守卫空洞
        // (修复前:started 已 true、start_failed 未置,Finish 被转发
        // 丢弃,整轮内容凭空消失)。本路径不落 app_log(失败经返回值
        // 上抛给调用方),无需 HOME 重定向。
        let (lazy, inner) = failing_pair();
        let err = lazy
            .send_update("c1", &TaggedUpdate::new(42, OutboundUpdate::Start))
            .await
            .expect_err("显式 Start 失败必须上抛");
        assert!(err.contains("mock 卡片创建失败"), "{err}");
        lazy.send_update(
            "c1",
            &TaggedUpdate::new(42, OutboundUpdate::Delta("中段".into())),
        )
        .await
        .unwrap();
        lazy.send_update(
            "c1",
            &TaggedUpdate::new(42, OutboundUpdate::Finish("完整答复".into())),
        )
        .await
        .unwrap();
        assert!(
            inner.updates.lock().unwrap().is_empty(),
            "Start 失败后不得再转发卡片更新: {:?}",
            inner.updates.lock().unwrap()
        );
        assert_eq!(
            inner.texts.lock().unwrap().as_slice(),
            &["完整答复".to_string()],
            "显式 Start 失败后的非空 Finish 必须走 push_text 兜底"
        );
    }

    #[tokio::test]
    async fn lazy_start_explicit_start_flushes_pending_toolstatus() {
        // (2026-09-29 复审第三轮 #4)显式 Start 路径同样 flush 暂存的
        // ToolStatus —— 此前暂存只在惰性补发路径 flush,显式 Start
        // (防御分支)会把暂存滞留丢弃。顺序:Start → ToolStatus → Delta。
        let (lazy, inner, gen) = lazy_pair();
        lazy.send_update(
            "c1",
            &TaggedUpdate::new(gen, OutboundUpdate::ToolStatus("暂存状态".into())),
        )
        .await
        .unwrap();
        lazy.send_update("c1", &TaggedUpdate::new(gen, OutboundUpdate::Start))
            .await
            .unwrap();
        lazy.send_update(
            "c1",
            &TaggedUpdate::new(gen, OutboundUpdate::Delta("正文".into())),
        )
        .await
        .unwrap();
        let got = inner.updates.lock().unwrap().clone();
        assert_eq!(
            got,
            vec![
                OutboundUpdate::Start,
                OutboundUpdate::ToolStatus("暂存状态".into()),
                OutboundUpdate::Delta("正文".into()),
            ],
            "显式 Start 成功后必须按序 flush 暂存的 ToolStatus: {got:?}"
        );
    }

    #[tokio::test]
    async fn lazy_start_send_grant_card_forwards_without_triggering_start_and_returns_message_id() {
        type RecordedGrantCard = (String, u64, String, String, String);

        struct GrantReceiptTransport {
            updates: std::sync::Mutex<Vec<OutboundUpdate>>,
            grants: std::sync::Mutex<Vec<RecordedGrantCard>>,
        }

        #[async_trait]
        impl ChannelTransport for GrantReceiptTransport {
            async fn send_update(
                &self,
                _chat_id: &str,
                update: &TaggedUpdate,
            ) -> Result<(), String> {
                self.updates.lock().unwrap().push(update.update.clone());
                Ok(())
            }
            async fn push_text(&self, _chat_id: &str, _text: &str) -> Result<(), String> {
                Ok(())
            }
            async fn send_grant_card(
                &self,
                chat_id: &str,
                generation: u64,
                title: &str,
                detail: &str,
                fingerprint: &str,
            ) -> Result<Option<String>, String> {
                self.grants.lock().unwrap().push((
                    chat_id.to_owned(),
                    generation,
                    title.to_owned(),
                    detail.to_owned(),
                    fingerprint.to_owned(),
                ));
                Ok(Some("om_card_123".into()))
            }
        }

        let inner = std::sync::Arc::new(GrantReceiptTransport {
            updates: std::sync::Mutex::new(Vec::new()),
            grants: std::sync::Mutex::new(Vec::new()),
        });
        let lazy = LazyStartTransport::new(inner.clone(), 99);
        let msg_id = lazy
            .send_grant_card("c1", 99, "tw", "detail", r#"{"t":"tw"}"#)
            .await
            .unwrap();
        assert_eq!(msg_id.as_deref(), Some("om_card_123"));
        assert!(
            inner.updates.lock().unwrap().is_empty(),
            "send_grant_card 不得触发惰性 Start"
        );
        assert_eq!(inner.grants.lock().unwrap().len(), 1);
    }
}
