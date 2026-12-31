//! 刷新型 LLMClient 包装(Phase 3 Task 5):凭据惰性解析 + 401 强制刷新
//! 重放一次。
//!
//! 语义(已裁决,勿改 —— brief D2):
//!   - [`ChatCredentialResolver::resolve`] 每次 `stream_chat` 调一次
//!     (`force_refresh=false`),在 **pump 任务内**做(不阻塞返回
//!     路径);Err = 固定哨兵串,原样进 [`LlmError::Api`](零 body 回显);
//!   - 唯一重试条件:resolver [`ChatCredentialResolver::refreshable`] 且本次
//!     stream **尚未产出任何 Ok item**,Err 恰为 [`LlmError::InvalidApiKey`]
//!     (openai_compatible 的 401 折叠点)——重试 = 带 rejected bearer 重新
//!     `resolve` 建 inner 并**重放同一 ChatRequest**;API Key 恒不重放;
//!   - **全程只重试一次**;重试后仍 401(仍未 yield)→
//!     [`ChatCredentialResolver::mark_rejected`] + 原样吐出该错误;
//!   - 已产出 Ok item 后的任何错误 → 不重试,原样吐;
//!   - **错误类型原样透传**(绝不改成 retryable —— agent 握手层会对
//!     retryable 再重试一次,叠加成双重重试);403 / `Http{..}` / `Api(..)`
//!     绝不触发刷新(不包内置 yunhou —— 它自带 force-refresh + 重放);
//!   - 容忍 future 被 drop(agent.rs 超时 / ⏹):drop 不 panic、不留脏
//!     状态(返回流 Drop 时中止其持有的 pump 任务)。
//!
//! 实现形状:内部 spawn 一个 pump 任务(状态机:resolve → 流 → 可能一次
//! 重试),外层 `Stream` 只转发 channel —— 与 `yunhou_chat` 的 relay 同款,
//! 不需要手写 `Future` 组合器。

use std::pin::Pin;
use std::sync::Arc;

use futures::future::BoxFuture;
use futures::{SinkExt, Stream, StreamExt};

use crate::llm::client::{ChatRequest, LLMClient, LlmError};
use crate::llm::provider::{aborted_finish_event, wait_abort_true, LlmEventStream, PreSendCheck};
use crate::llm::types::StreamEvent;

/// 凭据解析面(生产 = src-tauri `provider_chat.rs` 的实现,包
/// `resolve_bearer` + `auth_runtime().mark_expired`;测试注入 fake)。
///
/// `resolve` 的 Err 是**固定哨兵串**(oauth_expired / oauth_not_logged_in /
/// model_provider_no_api_key:<id> …)—— 本模块只做 `LlmError::Api(哨兵)`
/// 包装,不改写、不回显上游 body。
pub trait ChatCredentialResolver: Send + Sync {
    /// 是否具备 401 后刷新并重放的能力;API Key resolver 恒 false,401
    /// 原样透传且不进入二次标定。
    fn refreshable(&self) -> bool;
    /// `rejected = None` 常规读取(临期才刷);`Some(token)` = 上游刚拒绝了
    /// 这个 bearer,强制刷新一次(shell 映射 `ResolveMode::ForceAfter401
    /// { rejected_token }`)。**必须带真实被拒 token** —— resolver 据此识别
    /// 「并发请求已完成刷新」,避免迟到的 401 重复轮换 refresh token。
    fn resolve<'a>(&'a self, rejected: Option<&'a str>) -> BoxFuture<'a, Result<String, String>>;
    /// 重试后仍被拒:带上第二跳实际注入的 bearer 标记凭据失效;shell 仅在
    /// current 仍是这个 bearer 时置 expired,避免迟到 401 遮蔽并发新凭据。
    fn mark_rejected<'a>(&'a self, rejected_token: &'a str) -> BoxFuture<'a, ()>;
}

/// inner 客户端工厂:`bearer` = 本次解析出的凭据(api_key 与 oauth 统一,
/// 只存内存,不进日志 / 审计 / wire)。
pub type InnerClientFactory = Arc<dyn Fn(String) -> Arc<dyn LLMClient> + Send + Sync + 'static>;

/// 每跳凭据解析（含 OAuth 刷新与 Keychain 提交）成功后异步捕获当跳新鲜 `PreSendCheck` 的工厂。
///
/// 入参为本跳解析出的 `bearer`（仅驻留内存，用于核验该凭据在捕获瞬间仍为当前有效凭据，绝不落日志）。
/// 返回的 `PreSendCheck` 仅绑定本跳：刷新写 Keychain 在捕获之前完成，避免 OAuth 刷新自杀；
/// 若在 `resolve` 返回后、HTTP 发包前发生外部撤销或配置变更，该闭包返回 `Err(LlmError)` 拦截发包。
pub type PostResolveCheckFactory = Arc<
    dyn Fn(String) -> BoxFuture<'static, Result<PreSendCheck, LlmError>> + Send + Sync + 'static,
>;

/// 接受 `(bearer, per_hop_pre_send_check)` 的内层客户端工厂，用于将每跳组合后的
/// `PreSendCheck` 注入内层 `OpenAiCompatibleProvider`。
pub type CheckedInnerClientFactory =
    Arc<dyn Fn(String, Option<PreSendCheck>) -> Arc<dyn LLMClient> + Send + Sync + 'static>;

/// 刷新型 LLMClient 包装(见模块头注释的语义契约)。
pub struct RefreshingLlmClient {
    factory: CheckedInnerClientFactory,
    resolver: Arc<dyn ChatCredentialResolver>,
    /// 会话/SPA 级发包前同步末检（在每跳 resolve 前、resolve 后发包前、以及 401 重试跳发起前执行）。
    pre_send_check: Option<PreSendCheck>,
    /// 每跳 `resolver.resolve(...)` 成功后捕获新鲜版本票据的异步工厂；
    /// 与 `pre_send_check` 组合为当跳 `hop_check` 下传至内层客户端并在发包前复核。
    post_resolve_check_factory: Option<PostResolveCheckFactory>,
}

impl RefreshingLlmClient {
    pub fn new(factory: InnerClientFactory, resolver: Arc<dyn ChatCredentialResolver>) -> Self {
        Self::new_with_checked_factory(
            Arc::new(move |bearer, _hop_check| factory(bearer)),
            resolver,
        )
    }

    /// 构造支持按跳注入 `PreSendCheck` 的刷新型客户端。
    pub fn new_with_checked_factory(
        factory: CheckedInnerClientFactory,
        resolver: Arc<dyn ChatCredentialResolver>,
    ) -> Self {
        Self {
            factory,
            resolver,
            pre_send_check: None,
            post_resolve_check_factory: None,
        }
    }

    /// 注入会话/SPA 级发包前末检闭包；默认为 None 保持既有调用方不变。
    pub fn with_pre_send_check(mut self, check: Option<PreSendCheck>) -> Self {
        self.pre_send_check = check;
        self
    }

    /// 注入每跳 `resolve` 后新鲜度末检工厂（用于 OAuth 刷新提交后捕获新鲜版本票据）。
    pub fn with_post_resolve_check_factory(
        mut self,
        factory: Option<PostResolveCheckFactory>,
    ) -> Self {
        self.post_resolve_check_factory = factory;
        self
    }
}

/// pump 任务在 channel 上吐出的条目(与 `LLMClient::stream_chat` 的 item
/// 同形)。
type StreamItem = Result<StreamEvent, LlmError>;

/// 单跳打开结果：显式区分中止、发包前末检拒收（永不触发 401 重试）与正常打开结果。
enum OpenOutcome {
    Aborted,
    PreSendRejected(LlmError),
    Opened {
        bearer: Option<String>,
        result: Result<LlmEventStream, LlmError>,
    },
}

/// 解析凭据 → 捕获当跳新鲜末检 → 建 inner → 拿 stream。返回 `(stream, bearer)` —— bearer 交给
/// 重试跳当 `rejected`,让 resolver 能判断「这个 token 是否已被并发刷新」。
/// `factory` 是同步的,`resolve` 与 `post_resolve_check_factory` 均为 async。
#[allow(clippy::too_many_arguments)]
async fn open_stream(
    factory: &CheckedInnerClientFactory,
    resolver: &Arc<dyn ChatCredentialResolver>,
    pre_send_check: Option<&PreSendCheck>,
    post_resolve_check_factory: Option<&PostResolveCheckFactory>,
    rejected: Option<&str>,
    request: &ChatRequest,
    abort: &tokio::sync::watch::Receiver<bool>,
) -> OpenOutcome {
    if *abort.borrow() {
        return OpenOutcome::Aborted;
    }
    if let Some(check) = pre_send_check {
        if let Err(err) = check() {
            return OpenOutcome::PreSendRejected(err);
        }
    }

    // 先解析出 bearer,再建 inner。**即使握手失败也要把 bearer 带回去** ——
    // 上游最常见的 401 就是握手期返回的,重试跳必须知道「被拒的是哪个
    // token」,否则退化成无条件强制刷新(并发迟到 401 会重复轮换)。
    //
    // 注意：生产 OAuth resolver (`ProviderChatResolver`) 已把刷新与 Keychain 落盘封装在
    // 独立 spawn 的 `run_credential_transaction` 内；此处 `select!` 中止等待只丢弃本调用方的
    // JoinHandle 等待，不破坏单飞 refresh token 轮换的持久性。
    let mut abort_watch = abort.clone();
    let bearer = tokio::select! {
        biased;
        _ = wait_abort_true(&mut abort_watch) => {
            return OpenOutcome::Aborted;
        }
        res = resolver.resolve(rejected) => match res {
            Ok(bearer) => bearer,
            Err(error) => {
                return OpenOutcome::Opened {
                    bearer: None,
                    result: Err(LlmError::Api(error)),
                };
            }
        },
    };

    // resolve 完成后、捕获当跳票据前先复核 abort 与会话级 pre_send_check。
    if *abort.borrow() {
        return OpenOutcome::Aborted;
    }
    if let Some(check) = pre_send_check {
        if let Err(err) = check() {
            return OpenOutcome::PreSendRejected(err);
        }
    }

    // OAuth 刷新与 Keychain 落盘已于 resolve 内提交完成，此时捕获本跳新鲜度末检。
    let post_check = if let Some(capture) = post_resolve_check_factory {
        let mut abort_watch = abort.clone();
        tokio::select! {
            biased;
            _ = wait_abort_true(&mut abort_watch) => {
                return OpenOutcome::Aborted;
            }
            res = capture(bearer.clone()) => match res {
                Ok(check) => Some(check),
                Err(err) => return OpenOutcome::PreSendRejected(err),
            },
        }
    } else {
        None
    };

    let hop_check: Option<PreSendCheck> = match (pre_send_check.cloned(), post_check) {
        (Some(base), Some(post)) => Some(Arc::new(move || {
            base()?;
            post()
        })),
        (Some(base), None) => Some(base),
        (None, Some(post)) => Some(post),
        (None, None) => None,
    };

    // 构造 inner / 发包前立即复核 abort 与组合后的当跳末检。
    if *abort.borrow() {
        return OpenOutcome::Aborted;
    }
    if let Some(check) = &hop_check {
        if let Err(err) = check() {
            return OpenOutcome::PreSendRejected(err);
        }
    }

    let inner = factory(bearer.clone(), hop_check);
    let mut abort_watch = abort.clone();
    let opened = tokio::select! {
        biased;
        _ = wait_abort_true(&mut abort_watch) => {
            return OpenOutcome::Aborted;
        }
        res = inner.stream_chat(request.clone(), abort.clone()) => res,
    };
    OpenOutcome::Opened {
        bearer: Some(bearer),
        result: opened,
    }
}

/// 把 inner 流搬进 channel;正常结束返回 `Ok(outcome)`,首个 Err 返回
/// 打开一跳并把事件搬进 channel。**首个 Err 不上 channel**(返回给调用方
/// 判定 —— 401 折叠成的 [`LlmError::InvalidApiKey`] 且尚未 yield 时由重试
/// 吸收,消费端只见重试后的序列);非 401 错误或已 yield 后的错误由调用方
/// 原样转发。消费端 drop(channel closed)时立即退出,不泄漏上游流。
#[allow(clippy::too_many_arguments)]
async fn open_and_pump(
    factory: &CheckedInnerClientFactory,
    resolver: &Arc<dyn ChatCredentialResolver>,
    pre_send_check: Option<&PreSendCheck>,
    post_resolve_check_factory: Option<&PostResolveCheckFactory>,
    rejected: Option<&str>,
    request: &ChatRequest,
    abort: &tokio::sync::watch::Receiver<bool>,
    tx: &mut futures::channel::mpsc::Sender<StreamItem>,
) -> Attempt {
    let (bearer, opened) = match open_stream(
        factory,
        resolver,
        pre_send_check,
        post_resolve_check_factory,
        rejected,
        request,
        abort,
    )
    .await
    {
        OpenOutcome::Aborted => {
            let _ = tx.send(Ok(aborted_finish_event())).await;
            return Attempt::Ended;
        }
        OpenOutcome::PreSendRejected(error) => {
            return Attempt::Error {
                invalid_key: false,
                yielded_ok: false,
                error: Some(error),
                bearer: None,
            };
        }
        OpenOutcome::Opened { bearer, result } => (bearer, result),
    };
    let mut stream = match opened {
        Ok(stream) => stream,
        Err(error) => {
            return Attempt::Error {
                invalid_key: matches!(error, LlmError::InvalidApiKey),
                yielded_ok: false,
                error: Some(error),
                bearer,
            };
        }
    };
    let mut yielded_ok = false;
    let mut saw_finish = false;
    let mut abort_watch = abort.clone();
    loop {
        let next = tokio::select! {
            biased;
            _ = wait_abort_true(&mut abort_watch), if !saw_finish => {
                let _ = tx.send(Ok(aborted_finish_event())).await;
                return Attempt::Ended;
            }
            item = stream.next() => item,
        };
        match next {
            Some(Ok(event)) => {
                if matches!(event, StreamEvent::Finish { .. }) {
                    saw_finish = true;
                }
                yielded_ok = true;
                if tx.send(Ok(event)).await.is_err() {
                    return Attempt::Closed;
                }
            }
            Some(Err(error)) => {
                return Attempt::Error {
                    invalid_key: matches!(error, LlmError::InvalidApiKey),
                    yielded_ok,
                    error: Some(error),
                    bearer,
                };
            }
            None => return Attempt::Ended,
        }
    }
}

/// 一跳的结局。`Error.error` 只在「不重试、需要原样转发」的路径上取出
/// (重试成功时第一跳的错误被吸收,消费端看不到)。
enum Attempt {
    /// 流正常结束(Finish 之后 inner 自己结束)。
    Ended,
    /// 消费端已 drop。
    Closed,
    /// 首个错误(尚未转发)。
    Error {
        invalid_key: bool,
        yielded_ok: bool,
        error: Option<LlmError>,
        /// 本跳实际注入的 bearer(重试时作为 `rejected` 回传给 resolver,
        /// 让它识别「这个 token 已被并发刷新」,不再重复轮换)。
        bearer: Option<String>,
    },
}

impl Attempt {
    fn bearer(&self) -> Option<&str> {
        match self {
            Attempt::Error { bearer, .. } => bearer.as_deref(),
            _ => None,
        }
    }
}

impl Attempt {
    /// 未 yield 过的 401 —— 唯一的重试条件。
    fn retry_eligible(&self) -> bool {
        matches!(
            self,
            Attempt::Error {
                invalid_key: true,
                yielded_ok: false,
                ..
            }
        )
    }

    /// 把尚未转发的错误原样发出(错误类型不改写、不吞)。
    async fn forward_error(&mut self, tx: &mut futures::channel::mpsc::Sender<StreamItem>) {
        if let Attempt::Error { error, .. } = self {
            if let Some(error) = error.take() {
                let _ = tx.send(Err(error)).await;
            }
        }
    }
}

/// 返回流拥有 pump 的生命周期:即使上游静默或仍在解析凭据/握手,
/// 消费端因超时/取消丢弃流也会中止任务,释放其中持有的 future/连接。
struct PumpStream {
    rx: futures::channel::mpsc::Receiver<StreamItem>,
    task: tokio::task::JoinHandle<()>,
}

impl Stream for PumpStream {
    type Item = StreamItem;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        Pin::new(&mut self.get_mut().rx).poll_next(cx)
    }
}

impl Drop for PumpStream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[async_trait::async_trait]
impl LLMClient for RefreshingLlmClient {
    async fn stream_chat(
        &self,
        request: ChatRequest,
        abort: tokio::sync::watch::Receiver<bool>,
    ) -> Result<Pin<Box<dyn Stream<Item = StreamItem> + Send>>, LlmError> {
        let (mut tx, rx) = futures::channel::mpsc::channel::<StreamItem>(64);
        let factory = self.factory.clone();
        let resolver = self.resolver.clone();
        let pre_send_check = self.pre_send_check.clone();
        let post_resolve_check_factory = self.post_resolve_check_factory.clone();
        let task = tokio::spawn(async move {
            // 第一跳:常规解析(force = false),惰性在 pump 内首次执行。
            // 握手失败(stream_chat 直接 Err)与首个 stream item 的错误
            // 走**同一条**判定 —— 两者都是「本次流尚未产出 Ok item 的
            // 首个错误」。
            let mut attempt = open_and_pump(
                &factory,
                &resolver,
                pre_send_check.as_ref(),
                post_resolve_check_factory.as_ref(),
                None,
                &request,
                &abort,
                &mut tx,
            )
            .await;
            // 仅 refreshable(OAuth)resolver 可重试;同时要求本次流尚未产出
            // 任何 Ok item 且首个错误恰为 401 折叠成的 InvalidApiKey(403 是
            // Http{403} 不在此列)。其余情况原样吐、不重试、不二次标定。
            if !resolver.refreshable() || !attempt.retry_eligible() {
                attempt.forward_error(&mut tx).await;
                return;
            }
            // 401 重试跳发起前先复核 abort 与会话级 pre_send_check，避免已中止或已撤销时
            // 触发第二次 resolve / 强制刷新或发出重放请求。
            if *abort.borrow() {
                let _ = tx.send(Ok(aborted_finish_event())).await;
                return;
            }
            if let Some(check) = pre_send_check.as_ref() {
                if let Err(err) = check() {
                    let _ = tx.send(Err(err)).await;
                    return;
                }
            }
            // 重试跳:与第一跳同一条判定 —— 仍未 yield 且仍是
            // InvalidApiKey 才 mark_rejected(凭据确已被上游拒);错误原样
            // 发出,不吞不改写。
            let rejected = attempt.bearer().map(str::to_string);
            let mut retry = open_and_pump(
                &factory,
                &resolver,
                pre_send_check.as_ref(),
                post_resolve_check_factory.as_ref(),
                rejected.as_deref(),
                &request,
                &abort,
                &mut tx,
            )
            .await;
            if retry.retry_eligible() {
                // 重试后仍被拒(仍未 yield):带第二跳实际 bearer 条件标定;
                // 标定先于错误可见,避免消费端收到 Err 即 drop 取消本任务。
                if let Some(rejected) = retry.bearer() {
                    resolver.mark_rejected(rejected).await;
                }
            }
            retry.forward_error(&mut tx).await;
        });
        Ok(Box::pin(PumpStream { rx, task }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use futures::StreamExt;

    use crate::llm::types::FinishReason;

    // ─── 测试脚手架 ───────────────────────────────────────────────────

    /// 脚本化 inner:每次 stream_chat 弹一条脚本并记录收到的请求。
    /// `Handshake` = 直接 Err(握手失败);`Events` = 正常事件流;
    /// `EventsThenError` = 先吐事件再吐错误(流中途错误)。
    enum Script {
        Handshake(LlmError),
        Events(Vec<StreamEvent>),
        EventsThenError(Vec<StreamEvent>, LlmError),
    }

    #[derive(Clone)]
    struct Inner {
        scripts: Arc<Mutex<std::collections::VecDeque<Script>>>,
        requests: Arc<Mutex<Vec<ChatRequest>>>,
        calls: Arc<AtomicUsize>,
    }

    impl Inner {
        fn new(scripts: Vec<Script>) -> Self {
            Self {
                scripts: Arc::new(Mutex::new(scripts.into())),
                requests: Arc::new(Mutex::new(Vec::new())),
                calls: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    #[async_trait::async_trait]
    impl LLMClient for Inner {
        async fn stream_chat(
            &self,
            request: ChatRequest,
            _abort: tokio::sync::watch::Receiver<bool>,
        ) -> Result<Pin<Box<dyn Stream<Item = StreamItem> + Send>>, LlmError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.requests.lock().unwrap().push(request);
            let script = self
                .scripts
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| panic!("inner ran out of scripts"));
            match script {
                Script::Handshake(error) => Err(error),
                Script::Events(events) => {
                    Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
                }
                Script::EventsThenError(events, error) => Ok(Box::pin(futures::stream::iter(
                    events
                        .into_iter()
                        .map(Ok)
                        .chain(std::iter::once(Err(error))),
                ))),
            }
        }
    }

    /// fake resolver:记录每次 resolve 的 force 值与 mark_rejected 次数。
    struct FakeResolver {
        bearer: String,
        resolves: Mutex<Vec<Option<String>>>,
        rejects: AtomicUsize,
    }

    impl FakeResolver {
        fn new(bearer: &str) -> Arc<Self> {
            Arc::new(Self {
                bearer: bearer.to_string(),
                resolves: Mutex::new(Vec::new()),
                rejects: AtomicUsize::new(0),
            })
        }

        fn forces(&self) -> Vec<bool> {
            self.resolves
                .lock()
                .unwrap()
                .iter()
                .map(|rejected| rejected.is_some())
                .collect()
        }

        fn rejected_tokens(&self) -> Vec<Option<String>> {
            self.resolves.lock().unwrap().clone()
        }

        fn reject_count(&self) -> usize {
            self.rejects.load(Ordering::SeqCst)
        }
    }

    impl ChatCredentialResolver for FakeResolver {
        fn refreshable(&self) -> bool {
            true
        }

        fn resolve<'a>(
            &'a self,
            rejected: Option<&'a str>,
        ) -> BoxFuture<'a, Result<String, String>> {
            self.resolves
                .lock()
                .unwrap()
                .push(rejected.map(str::to_string));
            let bearer = self.bearer.clone();
            Box::pin(async move { Ok(bearer) })
        }

        fn mark_rejected<'a>(&'a self, _rejected_token: &'a str) -> BoxFuture<'a, ()> {
            self.rejects.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {})
        }
    }

    /// 每次 resolve 都 Err 固定哨兵的 fake(包装成 Api 哨兵)。
    struct FailingResolver;

    impl ChatCredentialResolver for FailingResolver {
        fn refreshable(&self) -> bool {
            true
        }

        fn resolve<'a>(
            &'a self,
            _rejected: Option<&'a str>,
        ) -> BoxFuture<'a, Result<String, String>> {
            Box::pin(async move { Err("oauth_expired".to_string()) })
        }

        fn mark_rejected<'a>(&'a self, _rejected_token: &'a str) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }
    }

    fn text(delta: &str) -> StreamEvent {
        StreamEvent::TextDelta {
            message_id: "m_1".to_string(),
            delta: delta.to_string(),
        }
    }

    fn finish() -> StreamEvent {
        StreamEvent::Finish {
            message_id: "m_1".to_string(),
            finish_reason: FinishReason::Stop,
            usage: None,
        }
    }

    fn request() -> ChatRequest {
        ChatRequest {
            model: "kimi-for-coding".to_string(),
            messages: vec![],
            tools: vec![],
            reasoning_model: None,
            thinking_enabled: false,
        }
    }

    /// 跑一次 stream_chat 并收集全部 item(含错误)。
    async fn drive(client: &RefreshingLlmClient) -> Vec<StreamItem> {
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let stream = client
            .stream_chat(request(), rx)
            .await
            .expect("stream_chat 返回路径不解析凭据,必须 Ok");
        stream.collect().await
    }

    /// 等 pump 任务落定:消费端 collect 返回只代表 channel 关闭,任务尾部
    /// 的 `mark_rejected` 可能还差一次调度 —— 断言任务侧副作用前先让出
    /// 执行权直到谓词成立(固定迭代上限,零墙钟依赖,不引入 flake)。
    async fn wait_until(label: &str, mut predicate: impl FnMut() -> bool) {
        for _ in 0..100 {
            if predicate() {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("pump 任务未在迭代上限内落定: {label}");
    }

    /// 等「resolve 调用序列 + inner 调用数」同时落定(只跑一跳的用例没有
    /// 可等待的尾部副作用,直接等目标形态出现)。
    async fn settled(resolver: &FakeResolver, inner: &Inner, forces: &[bool], calls: usize) {
        wait_until("resolver/inner 形态", || {
            resolver.forces() == forces && inner.calls.load(Ordering::SeqCst) == calls
        })
        .await;
    }

    // ─── Step 2:refreshing client 失败测试 ───────────────────────────

    /// ① 立即 401(握手 InvalidApiKey)→ 恰好一次 force refresh + 重放成功;
    /// 重放携带**同一 ChatRequest**。
    #[tokio::test]
    async fn handshake_401_forces_refresh_and_replays_once() {
        let inner = Inner::new(vec![
            Script::Handshake(LlmError::InvalidApiKey),
            Script::Events(vec![text("hi"), finish()]),
        ]);
        let inner_for_factory = inner.clone();
        let resolver = FakeResolver::new("BEARER-2");
        let client = RefreshingLlmClient::new(
            Arc::new(move |_bearer| Arc::new(inner_for_factory.clone()) as Arc<dyn LLMClient>),
            resolver.clone(),
        );

        let items = drive(&client).await;
        settled(&resolver, &inner, &[false, true], 2).await;
        assert_eq!(items.len(), 2, "重放成功:两个 Ok 事件");
        assert!(matches!(&items[0], Ok(StreamEvent::TextDelta { delta, .. }) if delta == "hi"));
        assert!(matches!(&items[1], Ok(StreamEvent::Finish { .. })));
        assert_eq!(
            resolver.forces(),
            vec![false, true],
            "第一跳 false,重试 true"
        );
        assert_eq!(
            resolver.rejected_tokens(),
            vec![None, Some("BEARER-2".to_string())],
            "重试必须带第一跳实际注入的 bearer(resolver 据此识别迟到 401)"
        );
        assert_eq!(resolver.reject_count(), 0, "重放成功不 mark_rejected");
        assert_eq!(inner.calls.load(Ordering::SeqCst), 2, "恰好两次 inner 调用");
        let requests = inner.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].model, requests[1].model, "重放同一请求");
    }

    /// ② 首 stream item 即 401(流内错误,尚未 yield 任何 Ok)→ 同样重试。
    #[tokio::test]
    async fn first_item_401_forces_refresh_and_replays_once() {
        let inner = Inner::new(vec![
            Script::EventsThenError(vec![], LlmError::InvalidApiKey),
            Script::Events(vec![text("ok"), finish()]),
        ]);
        let inner_for_factory = inner.clone();
        let resolver = FakeResolver::new("BEARER-2");
        let client = RefreshingLlmClient::new(
            Arc::new(move |_bearer| Arc::new(inner_for_factory.clone()) as Arc<dyn LLMClient>),
            resolver.clone(),
        );

        let items = drive(&client).await;
        settled(&resolver, &inner, &[false, true], 2).await;
        assert_eq!(items.len(), 2);
        assert!(matches!(&items[0], Ok(StreamEvent::TextDelta { delta, .. }) if delta == "ok"));
        assert_eq!(resolver.forces(), vec![false, true]);
        // 与握手孪生用例同断言:重试必须带回第一跳实际注入的 bearer,否则
        // 「迟到 401」可能拿错 token 去强制刷新(review round-4 M-5)。
        assert_eq!(
            resolver.rejected_tokens(),
            vec![None, Some("BEARER-2".to_string())],
            "流内 401 同样要带被拒 bearer"
        );
        assert_eq!(resolver.reject_count(), 0);
        assert_eq!(inner.calls.load(Ordering::SeqCst), 2);
    }

    /// ③ 已 yield 后 401 → 不刷新、不重试,错误原样吐。
    #[tokio::test]
    async fn error_after_first_item_does_not_refresh() {
        let inner = Inner::new(vec![Script::EventsThenError(
            vec![text("partial")],
            LlmError::InvalidApiKey,
        )]);
        let inner_for_factory = inner.clone();
        let resolver = FakeResolver::new("BEARER-1");
        let client = RefreshingLlmClient::new(
            Arc::new(move |_bearer| Arc::new(inner_for_factory.clone()) as Arc<dyn LLMClient>),
            resolver.clone(),
        );

        let items = drive(&client).await;
        settled(&resolver, &inner, &[false], 1).await;
        assert_eq!(items.len(), 2);
        assert!(matches!(&items[0], Ok(StreamEvent::TextDelta { .. })));
        assert!(matches!(&items[1], Err(LlmError::InvalidApiKey)));
        assert_eq!(resolver.forces(), vec![false], "已 yield 不得刷新");
        assert_eq!(resolver.reject_count(), 0);
        assert_eq!(inner.calls.load(Ordering::SeqCst), 1);
    }

    /// ④ 重试后仍 401(仍未 yield)→ mark_rejected 恰一次 + 原样错误。
    #[tokio::test]
    async fn second_401_marks_rejected_and_surfaces_original_error() {
        let inner = Inner::new(vec![
            Script::Handshake(LlmError::InvalidApiKey),
            Script::Handshake(LlmError::InvalidApiKey),
        ]);
        let inner_for_factory = inner.clone();
        let resolver = FakeResolver::new("BEARER-2");
        let client = RefreshingLlmClient::new(
            Arc::new(move |_bearer| Arc::new(inner_for_factory.clone()) as Arc<dyn LLMClient>),
            resolver.clone(),
        );

        let items = drive(&client).await;
        settled(&resolver, &inner, &[false, true], 2).await;
        wait_until("mark_rejected", || resolver.reject_count() == 1).await;
        assert_eq!(items.len(), 1);
        assert!(
            matches!(&items[0], Err(LlmError::InvalidApiKey)),
            "错误类型必须原样(不得改写成 retryable 的 Http / Network)"
        );
        assert_eq!(resolver.forces(), vec![false, true], "只重试一次");
        assert_eq!(resolver.reject_count(), 1, "恰一次 mark_rejected");
        assert_eq!(inner.calls.load(Ordering::SeqCst), 2, "不得第三次调用");
    }

    /// ⑤ `resolve(false)` 每次 stream_chat 都发(不缓存跨调用)。
    #[tokio::test]
    async fn resolve_is_invoked_per_stream_chat_call() {
        let inner = Inner::new(vec![
            Script::Events(vec![finish()]),
            Script::Events(vec![finish()]),
        ]);
        let inner_for_factory = inner.clone();
        let resolver = FakeResolver::new("BEARER-1");
        let client = RefreshingLlmClient::new(
            Arc::new(move |_bearer| Arc::new(inner_for_factory.clone()) as Arc<dyn LLMClient>),
            resolver.clone(),
        );

        drive(&client).await;
        settled(&resolver, &inner, &[false], 1).await;
        drive(&client).await;
        settled(&resolver, &inner, &[false, false], 2).await;
        assert_eq!(resolver.forces(), vec![false, false]);
        assert_eq!(inner.calls.load(Ordering::SeqCst), 2);
    }

    /// ⑥ 错误类型原样:403(Http{403})/ Network / Malformed / Api 一律
    /// 不触发刷新,且变体与字段逐字保留(非 retryable 语义不变)。
    #[tokio::test]
    async fn non_401_errors_pass_through_verbatim_without_refresh() {
        // LlmError 不实现 Clone:每个用例就地构造一次。
        let cases: Vec<fn() -> LlmError> = vec![
            || LlmError::Http {
                status: 403,
                message: "forbidden".to_string(),
                retryable: false,
                retry_after: None,
                upstream_kind: None,
            },
            || LlmError::Network("boom".to_string()),
            || LlmError::Malformed("bad json".to_string()),
            || LlmError::Api("oauth_expired".to_string()),
        ];
        for make_error in cases {
            let want = make_error();
            let inner = Inner::new(vec![Script::Handshake(make_error())]);
            let inner_for_factory = inner.clone();
            let resolver = FakeResolver::new("BEARER-1");
            let client = RefreshingLlmClient::new(
                Arc::new(move |_bearer| Arc::new(inner_for_factory.clone()) as Arc<dyn LLMClient>),
                resolver.clone(),
            );

            let items = drive(&client).await;
            assert_eq!(items.len(), 1);
            match &items[0] {
                Err(got) => {
                    assert_eq!(
                        std::mem::discriminant(got),
                        std::mem::discriminant(&want),
                        "变体必须原样: {got:?}"
                    );
                    assert_eq!(got.retryable(), want.retryable(), "retryable 语义不变");
                    assert_eq!(got.to_string(), want.to_string(), "错误文本原样");
                }
                other => panic!("expected Err, got {other:?}"),
            }
            assert_eq!(resolver.forces(), vec![false], "非 401 不得刷新: {want:?}");
            assert_eq!(resolver.reject_count(), 0, "非 401 不得 mark_rejected");
            assert_eq!(inner.calls.load(Ordering::SeqCst), 1, "非 401 不得重试");
        }
    }

    /// ⑦ 重放后事件序列 = 单次成功序列(无重复副作用):第一跳的
    /// 错误不落 channel,重放的事件不被第一跳污染。
    #[tokio::test]
    async fn replay_sequence_equals_single_success_sequence() {
        let inner = Inner::new(vec![
            Script::Handshake(LlmError::InvalidApiKey),
            Script::Events(vec![text("a"), text("b"), finish()]),
        ]);
        let inner_for_factory = inner.clone();
        let resolver = FakeResolver::new("BEARER-2");
        let client = RefreshingLlmClient::new(
            Arc::new(move |_bearer| Arc::new(inner_for_factory.clone()) as Arc<dyn LLMClient>),
            resolver.clone(),
        );

        let items = drive(&client).await;
        assert_eq!(items.len(), 3, "第一跳的 401 不得出现在序列里");
        let deltas: Vec<String> = items
            .iter()
            .filter_map(|item| match item {
                Ok(StreamEvent::TextDelta { delta, .. }) => Some(delta.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(deltas, vec!["a".to_string(), "b".to_string()]);
        assert!(matches!(items[2], Ok(StreamEvent::Finish { .. })));
    }

    /// ⑧ resolve 失败 → `LlmError::Api(<哨兵>)`,零 inner 调用、不重试。
    #[tokio::test]
    async fn resolver_failure_surfaces_api_sentinel_without_retry() {
        let inner = Inner::new(vec![Script::Events(vec![finish()])]);
        let inner_for_factory = inner.clone();
        let client = RefreshingLlmClient::new(
            Arc::new(move |_bearer| Arc::new(inner_for_factory.clone()) as Arc<dyn LLMClient>),
            Arc::new(FailingResolver),
        );

        let items = drive(&client).await;
        assert_eq!(items.len(), 1);
        match &items[0] {
            Err(LlmError::Api(sentinel)) => assert_eq!(sentinel, "oauth_expired"),
            other => panic!("expected Api(oauth_expired), got {other:?}"),
        }
        assert_eq!(
            inner.calls.load(Ordering::SeqCst),
            0,
            "resolve 失败不得建 inner"
        );
    }

    struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }

    struct StageProbe {
        started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        dropped: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    impl StageProbe {
        fn enter(&self) -> DropSignal {
            let guard = DropSignal(self.dropped.lock().unwrap().take());
            if let Some(tx) = self.started.lock().unwrap().take() {
                let _ = tx.send(());
            }
            guard
        }
    }

    struct SilentStream {
        _guard: DropSignal,
    }
    impl Stream for SilentStream {
        type Item = StreamItem;
        fn poll_next(
            self: Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            std::task::Poll::Pending
        }
    }

    struct HangingInner {
        handshake: bool,
        probe: Arc<StageProbe>,
    }
    #[async_trait::async_trait]
    impl LLMClient for HangingInner {
        async fn stream_chat(
            &self,
            _request: ChatRequest,
            _abort: tokio::sync::watch::Receiver<bool>,
        ) -> Result<Pin<Box<dyn Stream<Item = StreamItem> + Send>>, LlmError> {
            let guard = self.probe.enter();
            if self.handshake {
                futures::future::pending::<()>().await;
            }
            Ok(Box::pin(SilentStream { _guard: guard }))
        }
    }

    struct HangingResolver {
        probe: Arc<StageProbe>,
    }
    impl ChatCredentialResolver for HangingResolver {
        fn refreshable(&self) -> bool {
            false
        }
        fn resolve<'a>(
            &'a self,
            _rejected: Option<&'a str>,
        ) -> BoxFuture<'a, Result<String, String>> {
            Box::pin(async move {
                let _guard = self.probe.enter();
                futures::future::pending().await
            })
        }
        fn mark_rejected<'a>(&'a self, _token: &'a str) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }
    }

    #[tokio::test]
    async fn dropping_consumer_releases_resolver_handshake_and_silent_stream() {
        for phase in ["resolver", "handshake", "stream"] {
            let (started_tx, started) = tokio::sync::oneshot::channel();
            let (dropped_tx, dropped) = tokio::sync::oneshot::channel();
            let probe = Arc::new(StageProbe {
                started: Mutex::new(Some(started_tx)),
                dropped: Mutex::new(Some(dropped_tx)),
            });
            let inner: Arc<dyn LLMClient> = Arc::new(HangingInner {
                handshake: phase == "handshake",
                probe: probe.clone(),
            });
            let resolver: Arc<dyn ChatCredentialResolver> = if phase == "resolver" {
                Arc::new(HangingResolver { probe })
            } else {
                FakeResolver::new("test-bearer")
            };
            let client = RefreshingLlmClient::new(Arc::new(move |_| inner.clone()), resolver);
            let (_abort_tx, abort) = tokio::sync::watch::channel(false);
            let stream = client.stream_chat(request(), abort).await.unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), started)
                .await
                .unwrap()
                .unwrap();
            drop(stream);
            tokio::time::timeout(std::time::Duration::from_secs(5), dropped)
                .await
                .unwrap_or_else(|_| panic!("{phase} resource retained after consumer drop"))
                .unwrap();
        }
    }

    struct DelayedMarkResolver {
        marked: std::sync::atomic::AtomicBool,
    }
    impl ChatCredentialResolver for DelayedMarkResolver {
        fn refreshable(&self) -> bool {
            true
        }
        fn resolve<'a>(
            &'a self,
            _rejected: Option<&'a str>,
        ) -> BoxFuture<'a, Result<String, String>> {
            Box::pin(async { Ok("test-bearer".into()) })
        }
        fn mark_rejected<'a>(&'a self, _token: &'a str) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                tokio::task::yield_now().await;
                self.marked.store(true, Ordering::SeqCst);
            })
        }
    }

    #[tokio::test]
    async fn second_unauthorized_is_marked_before_consumer_can_drop_error() {
        let inner = Inner::new(vec![
            Script::Handshake(LlmError::InvalidApiKey),
            Script::Handshake(LlmError::InvalidApiKey),
        ]);
        let resolver = Arc::new(DelayedMarkResolver {
            marked: std::sync::atomic::AtomicBool::new(false),
        });
        let client =
            RefreshingLlmClient::new(Arc::new(move |_| Arc::new(inner.clone())), resolver.clone());
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let mut stream = client.stream_chat(request(), rx).await.unwrap();
        assert!(matches!(
            stream.next().await,
            Some(Err(LlmError::InvalidApiKey))
        ));
        drop(stream);
        assert!(resolver.marked.load(Ordering::SeqCst));
    }

    /// ⑨ 消费端提前 drop(agent 超时 / ⏹):不 panic;后续 drive 仍正常
    /// (无脏状态残留)。
    #[tokio::test]
    async fn dropping_consumer_mid_stream_is_safe() {
        let inner = Inner::new(vec![
            Script::EventsThenError(vec![text("a")], LlmError::InvalidApiKey),
            Script::Events(vec![finish()]),
        ]);
        let inner_for_factory = inner.clone();
        let resolver = FakeResolver::new("BEARER-2");
        let client = RefreshingLlmClient::new(
            Arc::new(move |_bearer| Arc::new(inner_for_factory.clone()) as Arc<dyn LLMClient>),
            resolver.clone(),
        );

        {
            let (_tx, rx) = tokio::sync::watch::channel(false);
            let mut stream = client.stream_chat(request(), rx).await.unwrap();
            let first = stream.next().await;
            assert!(matches!(first, Some(Ok(StreamEvent::TextDelta { .. }))));
            drop(stream);
        }
        // 返回流 Drop 中止 pump;再跑一跳
        // 证明没有脏状态把后续调用卡死。
        tokio::task::yield_now().await;
        let items = drive(&client).await;
        assert_eq!(items.len(), 1);
        assert!(matches!(items[0], Ok(StreamEvent::Finish { .. })));
    }

    // ─── Finding #11 回归测试（wiremock + 确定性 barrier） ─────────────

    #[tokio::test]
    async fn first_hop_abort_during_blocked_resolve_returns_aborted_with_zero_requests() {
        use crate::llm::openai_compatible::OpenAiCompatibleProvider;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw("data: [DONE]\n\n", "text/event-stream"),
            )
            .mount(&server)
            .await;

        struct BlockedFirstResolve {
            entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
            release: Arc<tokio::sync::Notify>,
        }
        impl ChatCredentialResolver for BlockedFirstResolve {
            fn refreshable(&self) -> bool {
                true
            }
            fn resolve<'a>(
                &'a self,
                _rejected: Option<&'a str>,
            ) -> BoxFuture<'a, Result<String, String>> {
                let entered = self.entered.lock().unwrap().take();
                let release = self.release.clone();
                Box::pin(async move {
                    if let Some(tx) = entered {
                        let _ = tx.send(());
                    }
                    release.notified().await;
                    Ok("tok-1".into())
                })
            }
            fn mark_rejected<'a>(&'a self, _token: &'a str) -> BoxFuture<'a, ()> {
                Box::pin(async {})
            }
        }

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let resolver = Arc::new(BlockedFirstResolve {
            entered: Mutex::new(Some(entered_tx)),
            release: release.clone(),
        });
        let uri = server.uri();
        let client = RefreshingLlmClient::new(
            Arc::new(move |bearer| {
                Arc::new(OpenAiCompatibleProvider::new(
                    bearer,
                    uri.clone(),
                    "kimi-for-coding".into(),
                )) as Arc<dyn LLMClient>
            }),
            resolver,
        );

        let (abort_tx, abort_rx) = tokio::sync::watch::channel(false);
        let stream = client.stream_chat(request(), abort_rx).await.unwrap();
        let collect = tokio::spawn(async move { stream.collect::<Vec<_>>().await });

        tokio::time::timeout(std::time::Duration::from_secs(2), entered_rx)
            .await
            .expect("必须进入第一跳 resolve")
            .unwrap();
        // 绝不唤醒 release：abort 必须在 resolver 阻塞期间立刻返回 Aborted。
        abort_tx.send(true).unwrap();

        let items = tokio::time::timeout(std::time::Duration::from_secs(2), collect)
            .await
            .expect("resolve 阻塞期间 abort 必须立刻返回，不得等待 resolver")
            .unwrap();
        assert_eq!(items.len(), 1);
        assert!(
            matches!(
                &items[0],
                Ok(StreamEvent::Finish {
                    finish_reason: FinishReason::Aborted,
                    usage: None,
                    ..
                })
            ),
            "expected FinishReason::Aborted, got {items:?}"
        );
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            0,
            "第一跳 resolve 中止后 wiremock 必须收到 0 请求"
        );
    }

    #[tokio::test]
    async fn first_hop_pre_send_check_rejection_after_resolve_sends_zero_requests() {
        use std::sync::atomic::AtomicBool;

        use crate::llm::openai_compatible::OpenAiCompatibleProvider;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw("data: [DONE]\n\n", "text/event-stream"),
            )
            .mount(&server)
            .await;

        struct FlipOnResolve {
            allowed: Arc<AtomicBool>,
        }
        impl ChatCredentialResolver for FlipOnResolve {
            fn refreshable(&self) -> bool {
                true
            }
            fn resolve<'a>(
                &'a self,
                _rejected: Option<&'a str>,
            ) -> BoxFuture<'a, Result<String, String>> {
                let allowed = self.allowed.clone();
                Box::pin(async move {
                    // 模拟 resolve 完成瞬间配置/凭据撤销。
                    allowed.store(false, Ordering::SeqCst);
                    Ok("tok-1".into())
                })
            }
            fn mark_rejected<'a>(&'a self, _token: &'a str) -> BoxFuture<'a, ()> {
                Box::pin(async {})
            }
        }

        let allowed = Arc::new(AtomicBool::new(true));
        let allowed_for_check = allowed.clone();
        let check: PreSendCheck = Arc::new(move || {
            if allowed_for_check.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(LlmError::Api("remote_spa_revoked".into()))
            }
        });

        let uri = server.uri();
        let check_for_inner = check.clone();
        let client = RefreshingLlmClient::new(
            Arc::new(move |bearer| {
                Arc::new(
                    OpenAiCompatibleProvider::new(bearer, uri.clone(), "kimi-for-coding".into())
                        .with_pre_send_check(Some(check_for_inner.clone())),
                ) as Arc<dyn LLMClient>
            }),
            Arc::new(FlipOnResolve { allowed }),
        )
        .with_pre_send_check(Some(check));

        let items = drive(&client).await;
        assert_eq!(items.len(), 1);
        assert!(
            matches!(&items[0], Err(LlmError::Api(msg)) if msg == "remote_spa_revoked"),
            "expected pre_send_check Err, got {items:?}"
        );
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            0,
            "resolve 后 pre_send_check 拒绝时 wiremock 必须收到 0 请求"
        );
    }

    #[tokio::test]
    async fn second_hop_401_abort_during_blocked_resolve_sends_exactly_one_request() {
        use crate::llm::openai_compatible::OpenAiCompatibleProvider;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        struct BlockSecondResolve {
            entered_second: Mutex<Option<tokio::sync::oneshot::Sender<Option<String>>>>,
            release: Arc<tokio::sync::Notify>,
        }
        impl ChatCredentialResolver for BlockSecondResolve {
            fn refreshable(&self) -> bool {
                true
            }
            fn resolve<'a>(
                &'a self,
                rejected: Option<&'a str>,
            ) -> BoxFuture<'a, Result<String, String>> {
                let rejected_owned = rejected.map(str::to_string);
                if rejected_owned.is_none() {
                    return Box::pin(async { Ok("tok-1".into()) });
                }
                let entered = self.entered_second.lock().unwrap().take();
                let release = self.release.clone();
                Box::pin(async move {
                    if let Some(tx) = entered {
                        let _ = tx.send(rejected_owned);
                    }
                    release.notified().await;
                    Ok("tok-2".into())
                })
            }
            fn mark_rejected<'a>(&'a self, _token: &'a str) -> BoxFuture<'a, ()> {
                Box::pin(async {})
            }
        }

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let uri = server.uri();
        let client = RefreshingLlmClient::new(
            Arc::new(move |bearer| {
                Arc::new(OpenAiCompatibleProvider::new(
                    bearer,
                    uri.clone(),
                    "kimi-for-coding".into(),
                )) as Arc<dyn LLMClient>
            }),
            Arc::new(BlockSecondResolve {
                entered_second: Mutex::new(Some(entered_tx)),
                release: release.clone(),
            }),
        );

        let (abort_tx, abort_rx) = tokio::sync::watch::channel(false);
        let stream = client.stream_chat(request(), abort_rx).await.unwrap();
        let collect = tokio::spawn(async move { stream.collect::<Vec<_>>().await });

        let rejected = tokio::time::timeout(std::time::Duration::from_secs(2), entered_rx)
            .await
            .expect("401 后必须进入第二跳 resolve")
            .unwrap();
        assert_eq!(rejected.as_deref(), Some("tok-1"));
        abort_tx.send(true).unwrap();

        let items = tokio::time::timeout(std::time::Duration::from_secs(2), collect)
            .await
            .expect("401 第二跳 resolve 阻塞期间 abort 必须立刻返回")
            .unwrap();
        assert_eq!(items.len(), 1);
        assert!(
            matches!(
                &items[0],
                Ok(StreamEvent::Finish {
                    finish_reason: FinishReason::Aborted,
                    usage: None,
                    ..
                })
            ),
            "expected FinishReason::Aborted, got {items:?}"
        );
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            1,
            "401 第二跳被 abort 阻断后 wiremock 必须恰好收到 1 次请求（零重放）"
        );
    }

    #[tokio::test]
    async fn second_hop_401_pre_send_check_rejection_after_resolve_sends_exactly_one_request() {
        use std::sync::atomic::AtomicBool;

        use crate::llm::openai_compatible::OpenAiCompatibleProvider;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        struct FlipOnSecondResolve {
            allowed: Arc<AtomicBool>,
        }
        impl ChatCredentialResolver for FlipOnSecondResolve {
            fn refreshable(&self) -> bool {
                true
            }
            fn resolve<'a>(
                &'a self,
                rejected: Option<&'a str>,
            ) -> BoxFuture<'a, Result<String, String>> {
                if rejected.is_none() {
                    return Box::pin(async { Ok("tok-1".into()) });
                }
                let allowed = self.allowed.clone();
                Box::pin(async move {
                    // 第二跳 resolve 返回瞬间撤销（在第二次 HTTP 发包前拦截）。
                    allowed.store(false, Ordering::SeqCst);
                    Ok("tok-2".into())
                })
            }
            fn mark_rejected<'a>(&'a self, _token: &'a str) -> BoxFuture<'a, ()> {
                Box::pin(async {})
            }
        }

        let allowed = Arc::new(AtomicBool::new(true));
        let allowed_for_check = allowed.clone();
        let check: PreSendCheck = Arc::new(move || {
            if allowed_for_check.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(LlmError::Api("remote_spa_revoked".into()))
            }
        });

        let uri = server.uri();
        let check_for_inner = check.clone();
        let client = RefreshingLlmClient::new(
            Arc::new(move |bearer| {
                Arc::new(
                    OpenAiCompatibleProvider::new(bearer, uri.clone(), "kimi-for-coding".into())
                        .with_pre_send_check(Some(check_for_inner.clone())),
                ) as Arc<dyn LLMClient>
            }),
            Arc::new(FlipOnSecondResolve { allowed }),
        )
        .with_pre_send_check(Some(check));

        let items = drive(&client).await;
        assert_eq!(items.len(), 1);
        assert!(
            matches!(&items[0], Err(LlmError::Api(msg)) if msg == "remote_spa_revoked"),
            "expected pre_send_check Err, got {items:?}"
        );
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            1,
            "401 第二跳 resolve 后 pre_send_check 失败时 wiremock 必须恰好收到 1 次请求（零重放）"
        );
    }

    #[tokio::test]
    async fn post_resolve_check_factory_captures_fresh_epoch_after_401_and_blocks_post_capture_bump(
    ) {
        use std::sync::atomic::AtomicU64;

        use crate::llm::openai_compatible::OpenAiCompatibleProvider;
        use wiremock::matchers::{header, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        let sse_ok = "data: {\"id\":\"t\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"t\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        Mock::given(method("POST"))
            .and(header("authorization", "Bearer tok-1"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(header("authorization", "Bearer tok-2"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(sse_ok, "text/event-stream"))
            .mount(&server)
            .await;

        struct BumpingOAuthResolver {
            cred_epoch: Arc<AtomicU64>,
        }
        impl ChatCredentialResolver for BumpingOAuthResolver {
            fn refreshable(&self) -> bool {
                true
            }
            fn resolve<'a>(
                &'a self,
                rejected: Option<&'a str>,
            ) -> BoxFuture<'a, Result<String, String>> {
                let cred_epoch = self.cred_epoch.clone();
                let is_retry = rejected.is_some();
                Box::pin(async move {
                    // 模拟第一跳主动刷新 / 第二跳 401 刷新写 keychain 递增凭据版本。
                    cred_epoch.fetch_add(1, Ordering::SeqCst);
                    Ok(if is_retry {
                        "tok-2".into()
                    } else {
                        "tok-1".into()
                    })
                })
            }
            fn mark_rejected<'a>(&'a self, _token: &'a str) -> BoxFuture<'a, ()> {
                Box::pin(async {})
            }
        }

        // Case 1: 刷新发生在 resolve 内（bump epoch），post_resolve_check_factory 在 resolve 之后
        // 捕获当跳新鲜 epoch，第一跳 401 后第二跳刷新不自杀并成功拿到响应。
        let cred_epoch = Arc::new(AtomicU64::new(0));
        let seen_bearers = Arc::new(Mutex::new(Vec::<String>::new()));
        let cred_for_factory = cred_epoch.clone();
        let seen_for_factory = seen_bearers.clone();
        let post_factory: PostResolveCheckFactory = Arc::new(move |bearer| {
            let cred = cred_for_factory.clone();
            let seen = seen_for_factory.clone();
            Box::pin(async move {
                seen.lock().unwrap().push(bearer);
                let captured = cred.load(Ordering::SeqCst);
                let check: PreSendCheck = Arc::new(move || {
                    if cred.load(Ordering::SeqCst) == captured {
                        Ok(())
                    } else {
                        Err(LlmError::Api(
                            "remote_byok_config_changed_or_revoked".into(),
                        ))
                    }
                });
                Ok(check)
            })
        });

        let uri = server.uri();
        let client = RefreshingLlmClient::new_with_checked_factory(
            Arc::new(move |bearer, hop_check| {
                Arc::new(
                    OpenAiCompatibleProvider::new(bearer, uri.clone(), "kimi-for-coding".into())
                        .with_pre_send_check(hop_check),
                ) as Arc<dyn LLMClient>
            }),
            Arc::new(BumpingOAuthResolver {
                cred_epoch: cred_epoch.clone(),
            }),
        )
        .with_post_resolve_check_factory(Some(post_factory));

        let items = drive(&client).await;
        assert!(
            items.iter().any(
                |item| matches!(item, Ok(StreamEvent::TextDelta { delta, .. }) if delta == "ok")
            ),
            "401 刷新后不应自杀，必须成功收到流式文本: {items:?}"
        );
        assert_eq!(
            *seen_bearers.lock().unwrap(),
            vec!["tok-1".to_string(), "tok-2".to_string()]
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 2);

        // Case 2: 第二跳 post_resolve_check_factory 捕获后、HTTP 发包前外部 bump epoch -> 0 重放。
        let server2 = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server2)
            .await;
        let cred_epoch2 = Arc::new(AtomicU64::new(0));
        let cred_for_factory2 = cred_epoch2.clone();
        let post_factory2: PostResolveCheckFactory = Arc::new(move |_bearer| {
            let cred = cred_for_factory2.clone();
            Box::pin(async move {
                let captured = cred.load(Ordering::SeqCst);
                let check: PreSendCheck = Arc::new(move || {
                    if cred.load(Ordering::SeqCst) == captured {
                        Ok(())
                    } else {
                        Err(LlmError::Api(
                            "remote_byok_config_changed_or_revoked".into(),
                        ))
                    }
                });
                Ok(check)
            })
        });
        let hop_count = Arc::new(AtomicUsize::new(0));
        let hop_for_hook = hop_count.clone();
        let cred_for_hook = cred_epoch2.clone();
        let pre_send_hook: crate::llm::provider::PreSendHook = Arc::new(move || {
            let hop = hop_for_hook.fetch_add(1, Ordering::SeqCst);
            let cred = cred_for_hook.clone();
            Box::pin(async move {
                if hop == 1 {
                    // 第二跳捕获新鲜票据之后、发包之前外部撤销递增 epoch。
                    cred.fetch_add(1, Ordering::SeqCst);
                }
            })
        });
        let uri2 = server2.uri();
        let client2 = RefreshingLlmClient::new_with_checked_factory(
            Arc::new(move |bearer, hop_check| {
                Arc::new(
                    OpenAiCompatibleProvider::new(bearer, uri2.clone(), "kimi-for-coding".into())
                        .with_pre_send_check(hop_check)
                        .with_pre_send_hook(Some(pre_send_hook.clone())),
                ) as Arc<dyn LLMClient>
            }),
            Arc::new(BumpingOAuthResolver {
                cred_epoch: cred_epoch2,
            }),
        )
        .with_post_resolve_check_factory(Some(post_factory2));

        let items2 = drive(&client2).await;
        assert_eq!(items2.len(), 1);
        assert!(
            matches!(&items2[0], Err(LlmError::Api(msg)) if msg == "remote_byok_config_changed_or_revoked"),
            "第二跳捕获后外部 bump 必须阻断发包: {items2:?}"
        );
        assert_eq!(
            server2.received_requests().await.unwrap().len(),
            1,
            "第二跳发包前外部撤销后必须零重放（总计仅第一跳 1 次请求）"
        );
    }
}
