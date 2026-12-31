//! 用户输入的粘贴批次与括号协议元数据；不保存正文，不解释自动工具写入。

use super::{
    Arc, InputValidationError, UserInputKind, UserInputTicket, WindowsPasteTree,
    USER_QUEUE_MAX_CHUNKS,
};

const CANCEL_PASTE: &[u8] = b"\x1b[201~\x03";

/// 前端只标记同一粘贴事件中的位置，不能指定前台身份。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
pub struct PasteChunk {
    id: uuid::Uuid,
    index: u8,
    count: u8,
}

#[derive(Debug)]
pub(super) struct PasteContinuation {
    chunk: PasteChunk,
    ticket: u64,
    raw: bool,
    target: String,
    tree: Option<Arc<WindowsPasteTree>>,
}

impl UserInputTicket {
    pub fn windows_paste_tree(&self) -> Option<&WindowsPasteTree> {
        self.observed_paste_tree.as_deref()
    }

    fn same_paste_observation(&self, other: &Option<Arc<WindowsPasteTree>>) -> bool {
        match (&self.observed_paste_tree, other) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => !cfg!(windows),
            _ => false,
        }
    }

    /// 持域复验后按 FIFO 顺序消费上张成功票的凭据。被拒票即使在等域前
    /// 就已退出，也会留下票号缺口，后续块不能在前台切回后重新接续。
    pub fn check_paste_chunk(
        &mut self,
        chunk: PasteChunk,
        expected: &str,
    ) -> Result<(), InputValidationError> {
        if !(2..=USER_QUEUE_MAX_CHUNKS).contains(&usize::from(chunk.count))
            || chunk.index >= chunk.count
        {
            return Err(InputValidationError::RejectedBeforeWrite);
        }
        let mut state = self
            .domain
            .inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.epoch != state.input_epoch {
            return Err(InputValidationError::RejectedBeforeWrite);
        }
        // 受付时有树，排队后 watcher 缺证，不能当作已确认换树。Unix 两端都无树。
        if self.observed_paste_tree.is_some() && state.observed_paste_tree.is_none() {
            return Err(InputValidationError::IncompleteInput);
        }
        if !self.same_paste_observation(&state.observed_paste_tree) {
            return Err(InputValidationError::RejectedBeforeWrite);
        }
        let raw = self.kind == UserInputKind::RawPaste;
        let previous = state.paste_continuation.take();
        let target = if chunk.index == 0 {
            expected.to_owned()
        } else {
            let previous = previous.ok_or(InputValidationError::RejectedBeforeWrite)?;
            if previous.chunk != chunk
                || previous.ticket != self.id
                || previous.raw != raw
                || previous.target != expected
                || !self.same_paste_observation(&previous.tree)
            {
                return Err(InputValidationError::RejectedBeforeWrite);
            }
            previous.target
        };
        // 本票的写前末检与下一票的接续凭据独立，尾块同样需要末检。
        self.checked_paste_tree = self.observed_paste_tree.clone();
        let index = chunk.index + 1;
        self.next_paste = (index < chunk.count).then_some(PasteContinuation {
            chunk: PasteChunk { index, ..chunk },
            ticket: self.id.wrapping_add(1),
            raw,
            target,
            tree: self.observed_paste_tree.clone(),
        });
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default)]
enum PasteMode {
    #[default]
    Closed,
    Open,
    Uncertain,
}

// 只保存两个六字节marker的有限公共前缀，不能容纳粘贴正文。
#[derive(Clone, Copy, Debug, Default)]
enum MarkerPrefix {
    #[default]
    None,
    Escape,
    Bracket,
    Two,
    TwoZero,
    Begin,
    End,
}

impl MarkerPrefix {
    fn might_begin(self) -> bool {
        !matches!(self, Self::None | Self::End)
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Protocol {
    mode: PasteMode,
    prefix: MarkerPrefix,
}

impl Protocol {
    fn needs_end(self) -> bool {
        !matches!(self.mode, PasteMode::Closed)
    }

    fn feed(&mut self, bytes: &[u8]) -> bool {
        let mut saw_begin = false;
        for byte in bytes {
            let fallback = if *byte == 0x1b {
                MarkerPrefix::Escape
            } else {
                MarkerPrefix::None
            };
            self.prefix = match (self.prefix, *byte) {
                (MarkerPrefix::Escape, b'[') => MarkerPrefix::Bracket,
                (MarkerPrefix::Bracket, b'2') => MarkerPrefix::Two,
                (MarkerPrefix::Two, b'0') => MarkerPrefix::TwoZero,
                (MarkerPrefix::TwoZero, b'0') => MarkerPrefix::Begin,
                (MarkerPrefix::TwoZero, b'1') => MarkerPrefix::End,
                (MarkerPrefix::Begin, b'~') => {
                    // Paste内的BEGIN是正文，不计嵌套；第一个END即可关闭。
                    self.mode = PasteMode::Open;
                    saw_begin = true;
                    MarkerPrefix::None
                }
                (MarkerPrefix::End, b'~') => {
                    self.mode = PasteMode::Closed;
                    MarkerPrefix::None
                }
                _ => fallback,
            };
        }
        saw_begin
    }
}

#[derive(Debug, Default)]
pub(super) struct UserPasteState {
    target: Option<String>,
    protocol: Protocol,
}

pub(super) struct PreparedWrite {
    cleanup: bool,
    after: Protocol,
}

impl PreparedWrite {
    pub(super) fn bytes<'a>(&self, original: &'a [u8]) -> &'a [u8] {
        if self.cleanup {
            CANCEL_PASTE
        } else {
            original
        }
    }
}

impl UserPasteState {
    /// 只能在writer锁和stale闸之后调用；失败可能只写出任意前缀。
    pub(super) fn prepare(
        &mut self,
        target: &str,
        original: &[u8],
        kind: UserInputKind,
    ) -> PreparedWrite {
        if self.target.as_deref() != Some(target) {
            self.target = Some(target.to_string());
            self.protocol = Protocol::default();
        }
        let mut prepared = PreparedWrite {
            cleanup: kind == UserInputKind::ManualCancel
                && original == b"\x03"
                && self.protocol.needs_end(),
            after: self.protocol,
        };
        // 裸粘贴不解释 BEGIN / END，也不跨正文拼接标记；保留同实例已有的恢复义务。
        let saw_begin = if kind == UserInputKind::RawPaste && !original.is_empty() {
            prepared.after.prefix = MarkerPrefix::None;
            false
        } else {
            let actual = prepared.bytes(original);
            prepared.after.feed(actual)
        };
        let may_be_open = self.protocol.needs_end()
            || self.protocol.prefix.might_begin()
            || saw_begin
            || prepared.after.prefix.might_begin();
        // 预扫描使用旧prefix与完整本次输入；即使BEGIN或END只写出一部分，
        // 也不能因一次失败误报Closed。未知正文成功不会消除Uncertain。
        self.protocol = Protocol {
            mode: if may_be_open {
                PasteMode::Uncertain
            } else {
                PasteMode::Closed
            },
            prefix: MarkerPrefix::None,
        };
        prepared
    }

    /// write_all与flush都成功后才能提交，在途计数归零之前完成发布。
    pub(super) fn commit(&mut self, target: &str, prepared: PreparedWrite) {
        if self.target.as_deref() == Some(target) {
            self.protocol = prepared.after;
        }
    }
}
