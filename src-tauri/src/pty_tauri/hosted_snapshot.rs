#![allow(dead_code)]
//! L5a 契约层：托管 PTY 热接回快照缓存（有界容量/TTL/分块读取）与前端 IPC 线级 DTO。

use base64::Engine as _;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use uuid::Uuid;

pub(crate) const MAX_LIVE_SNAPSHOT_ENTRIES: usize = 32;
pub(crate) const MAX_LIVE_SNAPSHOT_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const LIVE_SNAPSHOT_TTL: Duration = Duration::from_secs(300);
pub(crate) const LIVE_SNAPSHOT_CHUNK_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PtyHostMode {
    Hosted,
    InProcess,
    Degraded,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PtyHostStatusDto {
    pub mode: PtyHostMode,
    #[serde(default)]
    pub host_count: usize,
    #[serde(default)]
    pub live_sessions: usize,
    #[serde(default)]
    pub live_pane_ids: Vec<String>,
    #[serde(default)]
    pub live_pane_agents: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degraded_reason: Option<String>,
}

impl PtyHostStatusDto {
    pub(crate) fn in_process() -> Self {
        Self {
            mode: PtyHostMode::InProcess,
            host_count: 0,
            live_sessions: 0,
            live_pane_ids: Vec::new(),
            live_pane_agents: HashMap::new(),
            degraded_reason: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadLiveAttachSnapshotArgs {
    pub snapshot_id: String,
    #[serde(default)]
    pub offset: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscardLiveAttachSnapshotArgs {
    pub snapshot_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveAttachChunk {
    /// base64 编码的原始终端字节（供前端解码为 Uint8Array 后顺序写入 xterm）。
    pub data: String,
    pub next_offset: usize,
    pub done: bool,
}

/// 合并主屏尾部回滚与当前 `vt100` 屏态字节并严格约束在单快照上限内：
/// 绝不截断 `vt_state_snapshot`（避免破坏 ESC/CSI 模式序列），超限时只裁切
/// `primary_scrollback_tail` 头部并跳过最多 3 个 UTF-8 续字节。
pub(crate) fn compose_live_snapshot_bytes(
    primary_scrollback_tail: &[u8],
    vt_state_snapshot: &[u8],
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if vt_state_snapshot.len() > max_bytes {
        return Err("live_snapshot_too_large".to_string());
    }
    let avail = max_bytes - vt_state_snapshot.len();
    let tail = if primary_scrollback_tail.len() > avail {
        let raw = &primary_scrollback_tail[primary_scrollback_tail.len() - avail..];
        let mut skip = 0;
        while skip < raw.len() && skip < 3 && (raw[skip] & 0b1100_0000) == 0b1000_0000 {
            skip += 1;
        }
        &raw[skip..]
    } else {
        primary_scrollback_tail
    };
    let mut out = Vec::with_capacity(tail.len() + vt_state_snapshot.len());
    out.extend_from_slice(tail);
    out.extend_from_slice(vt_state_snapshot);
    Ok(out)
}

struct SnapshotEntry {
    pane_id: String,
    owner: Option<String>,
    bytes: Vec<u8>,
    created_at: Instant,
}

pub(crate) struct LiveAttachSnapshotStore {
    entries: Mutex<HashMap<String, SnapshotEntry>>,
    max_entries: usize,
    max_bytes: usize,
    ttl: Duration,
    chunk_bytes: usize,
}

impl Default for LiveAttachSnapshotStore {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveAttachSnapshotStore {
    pub(crate) fn new() -> Self {
        Self::with_limits(
            MAX_LIVE_SNAPSHOT_ENTRIES,
            MAX_LIVE_SNAPSHOT_BYTES,
            LIVE_SNAPSHOT_TTL,
            LIVE_SNAPSHOT_CHUNK_BYTES,
        )
    }

    pub(crate) fn with_limits(
        max_entries: usize,
        max_bytes: usize,
        ttl: Duration,
        chunk_bytes: usize,
    ) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(1),
            ttl,
            chunk_bytes: chunk_bytes.max(1),
        }
    }

    pub(crate) fn max_bytes(&self) -> usize {
        self.max_bytes
    }
    pub(crate) fn insert(&self, pane_id: String, bytes: Vec<u8>) -> Result<Option<String>, String> {
        self.insert_at(pane_id, bytes, Instant::now())
    }

    pub(crate) fn insert_owned(
        &self,
        pane_id: String,
        owner: String,
        bytes: Vec<u8>,
        replace_others: bool,
    ) -> Result<Option<String>, String> {
        self.insert_inner(pane_id, Some(owner), bytes, Instant::now(), replace_others)
    }

    pub(crate) fn insert_at(
        &self,
        pane_id: String,
        bytes: Vec<u8>,
        now: Instant,
    ) -> Result<Option<String>, String> {
        self.insert_inner(pane_id, None, bytes, now, true)
    }

    fn insert_inner(
        &self,
        pane_id: String,
        owner: Option<String>,
        bytes: Vec<u8>,
        now: Instant,
        replace_others: bool,
    ) -> Result<Option<String>, String> {
        if bytes.is_empty() {
            return Ok(None);
        }
        if bytes.len() > self.max_bytes {
            return Err("live_snapshot_too_large".to_string());
        }
        let mut map = self.entries.lock();
        map.retain(|_, e| now.saturating_duration_since(e.created_at) < self.ttl);
        map.retain(|_, e| e.pane_id != pane_id || (!replace_others && e.owner != owner));
        if map.len() >= self.max_entries {
            return Err("live_snapshot_capacity_reached".to_string());
        }
        let mut id = Uuid::new_v4().to_string();
        while map.contains_key(&id) {
            id = Uuid::new_v4().to_string();
        }
        map.insert(
            id.clone(),
            SnapshotEntry {
                pane_id,
                owner,
                bytes,
                created_at: now,
            },
        );
        Ok(Some(id))
    }

    pub(crate) fn read_chunk(
        &self,
        snapshot_id: &str,
        offset: usize,
    ) -> Result<LiveAttachChunk, String> {
        self.read_chunk_at(snapshot_id, offset, Instant::now())
    }

    pub(crate) fn read_chunk_at(
        &self,
        snapshot_id: &str,
        offset: usize,
        now: Instant,
    ) -> Result<LiveAttachChunk, String> {
        let mut map = self.entries.lock();
        map.retain(|_, e| now.saturating_duration_since(e.created_at) < self.ttl);
        let (encoded, next_offset, done) = {
            let entry = map
                .get(snapshot_id)
                .ok_or_else(|| "live_snapshot_not_found".to_string())?;
            let total = entry.bytes.len();
            if offset > total {
                return Err("live_snapshot_offset_out_of_bounds".to_string());
            }
            let end = offset.saturating_add(self.chunk_bytes).min(total);
            let encoded =
                base64::engine::general_purpose::STANDARD.encode(&entry.bytes[offset..end]);
            (encoded, end, end >= total)
        };
        if done {
            map.remove(snapshot_id);
        }
        Ok(LiveAttachChunk {
            data: encoded,
            next_offset,
            done,
        })
    }

    pub(crate) fn discard(&self, snapshot_id: &str) -> bool {
        self.entries.lock().remove(snapshot_id).is_some()
    }

    pub(crate) fn discard_for_pane(&self, pane_id: &str) {
        self.entries.lock().retain(|_, e| e.pane_id != pane_id);
    }

    pub(crate) fn discard_for_owner(&self, pane_id: &str, owner: &str) {
        self.entries
            .lock()
            .retain(|_, e| e.pane_id != pane_id || e.owner.as_deref() != Some(owner));
    }

    pub(crate) fn clear_all(&self) {
        self.entries.lock().clear();
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.lock().len()
    }
}

#[cfg(test)]
#[path = "hosted_snapshot_test.rs"]
mod tests;
