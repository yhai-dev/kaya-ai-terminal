//! LLM provider 共享发送前检查与中止原语。
//!
//! 供 `OpenAiCompatibleProvider`、`YunhouChatProvider`、`RefreshingLlmClient`
//! 与壳层 `CurrentProviderClient` 复用：
//! - [`PreSendCheck`]：发包前（以及 401 重试跳与 bearer 解析完成后）的最后一次同步撤销/版本检查；
//! - [`wait_abort_true`]：仅在 watch 值翻为 `true` 时完成，发送端 drop 时永久挂起，避免 `select!` 误判中止；
//! - [`aborted_stream`]：返回仅包含一条 `FinishReason::Aborted` 的流。

use std::pin::Pin;
use std::sync::Arc;

use futures::Stream;

use crate::llm::client::LlmError;
use crate::llm::types::{FinishReason, StreamEvent};

/// 统一的 LLM 流式事件返回类型。
pub type LlmEventStream = Pin<Box<dyn Stream<Item = Result<StreamEvent, LlmError>> + Send>>;

/// 发包前同步末检闭包：返回 `Err(LlmError)` 即立即 fail-closed 拦截，零网络发送。
pub type PreSendCheck = Arc<dyn Fn() -> Result<(), LlmError> + Send + Sync>;

/// 仅测试 / `test-helpers` 暴露的发包前异步观测钩子，用于在复核/构造完成后、
/// 实际发出 HTTP 请求前确定性暂停并注入状态变化。
#[cfg(any(test, feature = "test-helpers"))]
pub type PreSendHook = Arc<dyn Fn() -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

/// 挂起直到 abort watch 值翻为 `true`。
///
/// 若进入时值已为 `true` 则立即返回；若发送端在值仍为 `false` 时被 drop
/// (`changed()` 返回 `Err`)，则永久挂起 (`pending()`)，避免在 `tokio::select!`
/// 中被误判为已中止。
pub async fn wait_abort_true(abort: &mut tokio::sync::watch::Receiver<bool>) {
    if *abort.borrow() {
        return;
    }
    while abort.changed().await.is_ok() {
        if *abort.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await
}

/// 构造单条 `FinishReason::Aborted` 事件（与各 provider / adapter 约定一致）。
pub fn aborted_finish_event() -> StreamEvent {
    StreamEvent::Finish {
        message_id: format!("m_{}", uuid::Uuid::new_v4().simple()),
        finish_reason: FinishReason::Aborted,
        usage: None,
    }
}

/// 构造只发射一条 `Ok(StreamEvent::Finish { finish_reason: Aborted, usage: None })` 的流。
pub fn aborted_stream() -> LlmEventStream {
    Box::pin(futures::stream::once(std::future::ready(Ok(
        aborted_finish_event(),
    ))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    #[tokio::test]
    async fn wait_abort_true_returns_immediately_when_already_true() {
        let (_tx, mut rx) = tokio::sync::watch::channel(true);
        tokio::select! {
            biased;
            _ = wait_abort_true(&mut rx) => {}
            _ = tokio::task::yield_now() => panic!("已置 true 时 wait_abort_true 必须立即返回"),
        }
    }

    #[tokio::test]
    async fn wait_abort_true_wakes_when_flipped_to_true() {
        let (tx, mut rx) = tokio::sync::watch::channel(false);
        let waiter = tokio::spawn(async move {
            wait_abort_true(&mut rx).await;
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished(), "未置 true 前不得提前返回");
        tx.send(true).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .expect("置 true 后必须立即唤醒")
            .unwrap();
    }

    #[tokio::test]
    async fn wait_abort_true_stays_pending_when_sender_dropped_while_false() {
        let (tx, mut rx) = tokio::sync::watch::channel(false);
        drop(tx);
        let mut fut = Box::pin(wait_abort_true(&mut rx));
        // 多次 poll 均必须保持 Pending，绝不能把 sender drop 误判为 abort。
        for _ in 0..5 {
            tokio::select! {
                biased;
                _ = &mut fut => panic!("sender drop 且值为 false 时不得误触发 abort"),
                _ = tokio::task::yield_now() => {}
            }
        }
    }

    #[tokio::test]
    async fn aborted_stream_emits_single_aborted_finish_event() {
        let items: Vec<_> = aborted_stream().collect().await;
        assert_eq!(items.len(), 1);
        assert!(matches!(
            &items[0],
            Ok(StreamEvent::Finish {
                message_id,
                finish_reason: FinishReason::Aborted,
                usage: None,
            }) if message_id.starts_with("m_")
        ));
    }
}
