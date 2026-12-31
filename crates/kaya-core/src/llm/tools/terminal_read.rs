// crates/kaya-core/src/llm/tools/terminal_read.rs
//
//! terminal_read tool — read-only view into the user's shell tabs.
//!
//! Privacy contract (spec
//! `docs/superpowers/specs/2026-08-09-terminal-read-tool-design.md` §5):
//! ALL terminal text passes through `scrub_text` at the user's
//! configured ScrubLevel before it reaches the LLM. The store itself
//! never leaves the process. This tool is registered by the desktop
//! app only (kaya-cli has no tabs).

use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::llm::locale::Locale;
use crate::llm::scrub::{scrub_text, ScrubLevel};
use crate::llm::tool_registry::{Tool, ToolError, ToolResult};
use crate::pty::TerminalHistoryStore;

pub const DEFAULT_TAIL_KB: u64 = 8;
pub const MAX_TAIL_KB: u64 = 32;

pub struct TerminalReadTool {
    pub store: TerminalHistoryStore,
    /// Shared scrub level — same Arc the RunShellTool holds.
    pub scrub_level: Arc<tokio::sync::Mutex<ScrubLevel>>,
    // A 工作流(2026-08-16):清单 fg 列的数据源。writers 取前台进程组
    // (tcgetpgrp),grants 判授权,catalog 是白名单;均与 TerminalWriteTool
    // 共享同一实例(llm_commands.rs 注入)。
    pub writers: crate::pty::writer_store::TerminalWriterStore,
    pub grants: crate::llm::control_grants::ControlGrantStore,
    pub catalog: std::sync::Arc<crate::agents::catalog::Catalog>,
    /// 本工具实例所属会话。alt 快照去重指纹按它分键(见
    /// `TerminalHistoryEntry::screen_snapshot_changed`):不同会话
    /// 读同一未变画面必须各自先拿到一次全量,不能让会话 A 的读取
    /// 把会话 B 去重掉(复审修复 2026-08-17)。llm_commands.rs 注入,
    /// 与 TerminalWriteTool 的 conversation_id 同一来源。
    pub conversation_id: String,
    pub allowed_tabs: Option<std::collections::HashSet<String>>,
    pub remote_bridge: Option<Arc<dyn crate::remote::peer_agent_access::RemoteAgentBridge>>,
    pub strict_scrub: bool,
    pub allow_local_agy: bool,
    pub state_registry: Option<crate::agents::state_registry::AgentStateRegistry>,
}

#[derive(Deserialize)]
struct Args {
    tab_id: Option<String>,
    tail_kb: Option<u64>,
    device_id: Option<String>,
}

#[async_trait]
impl Tool for TerminalReadTool {
    fn name(&self) -> &str {
        "terminal_read"
    }

    fn description(&self, locale: Locale) -> Cow<'_, str> {
        // 本地化(2026-10-06):zh 文案逐字节冻结,en 同义全译。
        if locale.is_zh() {
            Cow::Borrowed(
                "查看用户 shell 终端 tab 的近期输出(本工具只读;需要向终端写入时改用 terminal_write 工具)。\
                 不传参数返回 tab 清单(序号 / tab_id / cwd / 是否存活 / 前台 AI CLI 与授权态(fg=...)，目录为进程采样快照);\
                 传 tab_id 返回该 tab 最近的终端输出尾部(已去 ANSI 控制序列);\
                 若该 tab 正在跑全屏 TUI(vim/lazygit/AI CLI 等),返回 TUI 的实时画面快照\
                 (含光标位置;画面是易变的,读取后可能已变化,需要最新状态时重新读)。\
                 用途:用户问「这个 tab 在跑什么」「各 tab 状态如何」「刚才那个命令报错是什么」时调用。\
                 输出在送达你之前已过 secret 脱敏([REDACTED:<type>] 替换),可能不完整。\
                 返回以 [host] 开头说明特殊情况:buffer 为空(该 tab 暂无输出)\
                 ——这不是「tab 空闲」,不要脑补状态。",
            )
        } else {
            Cow::Borrowed(
                "View recent output of the user's shell terminal tabs (this tool is read-only; to write \
                 to a terminal, use the terminal_write tool instead). \
                 With no arguments, returns the tab list (index / tab_id / cwd / alive / foreground \
                 AI CLI and its authorization state (fg=...); cwd is a process snapshot); \
                 with tab_id, returns the tail of that tab's recent terminal output (ANSI control \
                 sequences stripped); \
                 if the tab is running a full-screen TUI (vim/lazygit/AI CLI etc.), returns a live \
                 snapshot of the TUI screen (including cursor position; the screen is volatile and may \
                 have changed after reading — re-read when you need the latest state). \
                 Use when the user asks \"what is this tab running\", \"what is the status of each tab\", \
                 or \"what was the error from that command just now\". \
                 Output is secret-scrubbed before it reaches you ([REDACTED:<type>] replacements) and \
                 may be incomplete. \
                 A return starting with [host] marks a special condition: empty buffer (no output for \
                 this tab yet) — that is NOT \"tab idle\"; do not imagine a state.",
            )
        }
    }

    fn parameters_schema(&self, locale: Locale) -> Value {
        let (tab_id_desc, tail_kb_desc, device_id_desc) = if locale.is_zh() {
            (
                "要读取的 tab id;缺省返回 tab 清单",
                "返回尾部大小(KB),默认 8,上限 32",
                "可选:目标设备 device_id;跨设备同名 tab 消歧或按设备过滤清单时使用",
            )
        } else {
            (
                "tab id to read; omit to get the tab list",
                "tail size to return (KB), default 8, max 32",
                "optional target device_id; use to filter list or disambiguate matching remote tab_id",
            )
        };
        json!({
            "type": "object",
            "properties": {
                "tab_id": {
                    "type": "string",
                    "description": tab_id_desc
                },
                "tail_kb": {
                    "type": "number",
                    "description": tail_kb_desc
                },
                "device_id": {
                    "type": "string",
                    "description": device_id_desc
                }
            },
            "required": []
        })
    }

    async fn execute(
        &self,
        args: Value,
        abort_rx: tokio::sync::watch::Receiver<bool>,
        locale: Locale,
    ) -> Result<ToolResult, ToolError> {
        self.execute_inner(
            args,
            abort_rx,
            locale,
            crate::agents::running::process_snapshot,
            native_tab_fg_agy_probe,
        )
        .await
    }
}

impl TerminalReadTool {
    #[cfg(test)]
    async fn execute_with_probe(
        &self,
        args: Value,
        abort_rx: tokio::sync::watch::Receiver<bool>,
        locale: Locale,
        snapshot: fn() -> Vec<crate::agents::running::ProcRow>,
        probe: fn(
            &crate::pty::writer_store::FgDetectFd,
            &crate::agents::catalog::Catalog,
            &[crate::agents::running::ProcRow],
        ) -> TabFgAgyProbe,
    ) -> Result<ToolResult, ToolError> {
        self.execute_inner(args, abort_rx, locale, snapshot, probe)
            .await
    }

    async fn execute_inner(
        &self,
        args: Value,
        _abort_rx: tokio::sync::watch::Receiver<bool>,
        locale: Locale,
        snapshot: fn() -> Vec<crate::agents::running::ProcRow>,
        probe: fn(
            &crate::pty::writer_store::FgDetectFd,
            &crate::agents::catalog::Catalog,
            &[crate::agents::running::ProcRow],
        ) -> TabFgAgyProbe,
    ) -> Result<ToolResult, ToolError> {
        let args: Args =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
        let zh = locale.is_zh();
        let device_id = super::validate_optional_device_id(args.device_id.as_deref())?;

        // Decide list-vs-read FIRST: the list path only snapshots
        // per-tab metadata — it must not copy every buffer (up to
        // 64 KiB/tab) it never uses.
        let Some(tab_id) = args.tab_id.as_deref() else {
            let self_device_id = super::effective_remote_bridge(self.remote_bridge.as_deref())
                .and_then(|bridge| bridge.self_device_id())
                .filter(|id| !id.is_empty());
            let include_local = device_id
                .as_deref()
                .is_none_or(|id| self_device_id.as_deref() == Some(id));
            let (local_out, has_local_agy) = if include_local {
                let store = self.store.clone();
                let writers = self.writers.clone();
                let catalog = self.catalog.clone();
                let grants = self.grants.clone();
                let allowed = self.allowed_tabs.clone();
                let allow_local_agy = self.allow_local_agy;
                let state_registry = self.state_registry.clone();
                tokio::task::spawn_blocking(move || {
                    let sample_catalog = catalog.clone();
                    render_terminal_list_with_flags(
                        store,
                        writers,
                        catalog,
                        grants,
                        allowed,
                        allow_local_agy,
                        state_registry,
                        snapshot,
                        |_, fd, rows| native_list_sample(fd, &sample_catalog, rows),
                        crate::agents::instance::process_cwd,
                    )
                })
                .await
                .map_err(|e| ToolError::Execution(e.to_string()))?
            } else {
                (String::new(), false)
            };
            let local_level = *self.scrub_level.lock().await;
            let remote_section = self.render_remote_list(device_id.as_deref(), local_level);
            let output = merge_local_and_remote_list(include_local, &local_out, &remote_section);
            return Ok(ToolResult {
                output,
                metadata: has_local_agy.then(|| json!({ "localAgy": true })),
            });
        };

        if let Some(allowed) = &self.allowed_tabs {
            if !allowed.contains(tab_id) {
                return Err(ToolError::TargetNotFound(format!(
                    "unknown tab_id {tab_id:?}; tab is out of scope for this request"
                )));
            }
        }

        let tail_kb = args
            .tail_kb
            .unwrap_or(DEFAULT_TAIL_KB)
            .clamp(1, MAX_TAIL_KB);
        let local_level = *self.scrub_level.lock().await;
        let mut has_local = self
            .store
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(tab_id);
        if has_local
            && !self.allow_local_agy
            && is_local_tab_agy_excluded_with_runner(
                tab_id,
                &self.writers,
                &self.catalog,
                self.state_registry.as_ref(),
                snapshot,
                probe,
            )
            .await?
        {
            has_local = false;
        }
        match super::resolve_target_or_err(
            tab_id,
            device_id.as_deref(),
            has_local,
            self.remote_bridge.as_deref(),
            zh,
            self.strict_scrub,
            local_level,
        )? {
            super::ResolvedToolTarget::Remote(entry) => {
                let bridge = super::effective_remote_bridge(self.remote_bridge.as_deref())
                    .ok_or_else(|| ToolError::Execution("remote_bridge_unavailable".into()))?;
                let remote_max_tail_kb =
                    (crate::remote::peer_protocol::PEER_SCREEN_MAX_BYTES as u64 / 1024).max(1);
                let remote_tail_kb = tail_kb.clamp(1, remote_max_tail_kb);
                let remote = bridge
                    .read_screen(&entry, Some(remote_tail_kb), self.strict_scrub)
                    .await
                    .map_err(|code| {
                        super::map_peer_error(code, &format!("{}:{tab_id}", entry.device_id), zh)
                    })?;
                let scrub_result =
                    super::scrub_remote_text(&remote.text, self.strict_scrub, local_level);
                let max_bytes =
                    usize::try_from(remote_tail_kb.saturating_mul(1024)).unwrap_or(usize::MAX);
                let local_truncated = scrub_result.text.len() > max_bytes;
                let body = if local_truncated {
                    crate::pty::history::tail_text(&scrub_result.text, max_bytes)
                } else {
                    scrub_result.text
                };
                let truncated = remote.truncated || local_truncated;
                if body.trim().is_empty() {
                    return Ok(ToolResult {
                        output: if zh {
                            "[host] 远程终端画面为空或内容均被脱敏。".to_string()
                        } else {
                            "[host] remote terminal output is empty or all content was redacted."
                                .to_string()
                        },
                        metadata: Some(json!({
                            "remote": true,
                            "deviceId": entry.device_id,
                            "hadRedactions": scrub_result.had_redactions,
                        })),
                    });
                }
                let output = if truncated {
                    let hint = if remote_tail_kb < remote_max_tail_kb {
                        if zh {
                            "(可用更大的 tail_kb 重读)"
                        } else {
                            "(re-read with a larger tail_kb)"
                        }
                    } else if zh {
                        "(tail_kb 已到上限)"
                    } else {
                        "(tail_kb already at its cap)"
                    };
                    if zh {
                        format!(
                            "[host] 远程输出超过 {remote_tail_kb} KB,更早的滚动历史已省略{hint}:\n{body}"
                        )
                    } else {
                        format!(
                            "[host] remote output exceeds {remote_tail_kb} KB, earlier scrollback omitted{hint}:\n{body}"
                        )
                    }
                } else {
                    body
                };
                return Ok(ToolResult {
                    output,
                    metadata: Some(json!({
                        "remote": true,
                        "deviceId": entry.device_id,
                        "hadRedactions": scrub_result.had_redactions,
                        "redactions": scrub_result.redactions,
                        "truncated": truncated,
                    })),
                });
            }
            super::ResolvedToolTarget::Local => {}
        }
        let max_bytes = usize::try_from(tail_kb * 1024).unwrap_or(usize::MAX);
        let (alive, alt, is_empty, buf, snap, tail_changed) = {
            // 毒化容错同 tab 清单路径(2026-09-11 事故)。
            // 锁序不变量(2026-10-04,C3):map 锁内只取 entry 句柄
            // (缺失时顺带取 valid 清单),读取在 entry 锁内做。
            let entry = {
                let g = self.store.lock().unwrap_or_else(|e| e.into_inner());
                match g.get(tab_id) {
                    Some(e) => e.clone(),
                    None => {
                        return Err(ToolError::TargetNotFound(format!(
                            "unknown tab_id {tab_id:?}; use terminal_read without tab_id to list visible tabs"
                        )));
                    }
                }
            };
            let mut e = entry.lock().unwrap_or_else(|p| p.into_inner());
            let alive = e.alive.load(std::sync::atomic::Ordering::SeqCst);
            let alt = e.in_alt_screen();
            let is_empty = e.is_empty();
            let buf = if alt || is_empty {
                String::new()
            } else {
                e.buf_snapshot()
            };
            // P0-3(2026-09-22):非 alt 路径在锁内记录/比对 buffer 指纹
            // (按 conversation_id 分键,与 alt 快照去重同构);窗口放大
            // (max_bytes 超过本会话已服务范围)必须放行,否则 tail_kb
            // 升级重读会被错判「无新输出」(2026-09-22 发版 review 修复)。
            let tail_changed =
                !alt && !is_empty && e.tail_read_changed(&self.conversation_id, &buf, max_bytes);
            // alt 路径取快照的同时记录/比对文本指纹(按本会话分键
            // 去重,见 screen_snapshot_changed);窗口放大必须放行
            // (2026-09-22 发版 review 修复)。
            let snap = if alt {
                e.screen_snapshot_changed(&self.conversation_id, max_bytes)
            } else {
                None
            };
            (alive, alt, is_empty, buf, snap, tail_changed)
        };

        let touched_local_agy = if self.allow_local_agy {
            is_local_tab_detected_as_agy_with_runner(
                tab_id,
                &self.writers,
                &self.catalog,
                self.state_registry.as_ref(),
                snapshot,
                probe,
            )
            .await
        } else {
            false
        };

        let result = if alt {
            // P0 (2026-08-16, chat-tui-orchestration): 返回 vt100 网格
            // 的实时画面快照,替代原来的「捕获暂停」空标记。网格缺失
            // 是防御性分支(公共 feed 路径进入 alt-screen 必建网格)。
            let Some((snap, changed)) = snap else {
                return Ok(with_local_agy_metadata(
                    ToolResult {
                        output: "[host] this tab is running a full-screen TUI but no screen snapshot is available yet."
                            .to_string(),
                        metadata: Some(json!({ "inAltScreen": true, "alive": alive })),
                    },
                    touched_local_agy,
                ));
            };
            // 快照指纹去重(按 conversation_id 分键):文本与本会话
            // 上次读取一致时不再全量重发整屏(烧 token 与每轮工具
            // 预算);光标/尺寸照常带出最新值。
            if !changed {
                return Ok(with_local_agy_metadata(
                    ToolResult {
                        output: if zh {
                            format!(
                                "[host] 画面与上次读取一致(光标 row={} col={},画面 {}x{})",
                                snap.cursor_row, snap.cursor_col, snap.rows, snap.cols
                            )
                        } else {
                            format!(
                                "[host] screen unchanged since last read (cursor row={} col={}, screen {}x{})",
                                snap.cursor_row, snap.cursor_col, snap.rows, snap.cols
                            )
                        },
                        metadata: Some(json!({
                            "inAltScreen": true,
                            "alive": alive,
                            "unchanged": true,
                            "cursor": { "row": snap.cursor_row, "col": snap.cursor_col },
                            "screen": { "rows": snap.rows, "cols": snap.cols },
                        })),
                    },
                    touched_local_agy,
                ));
            }
            let truncated = snap.text.len() > max_bytes;
            let text = crate::pty::history::tail_text(&snap.text, max_bytes);

            // ── Privacy gate: scrub BEFORE the text reaches the LLM ──
            let level = if self.strict_scrub {
                ScrubLevel::Strict
            } else {
                *self.scrub_level.lock().await
            };
            let scrub_result = scrub_text(&text, level);

            // 截断标记必须进 output 文本本身:metadata 模型看不到,
            // 不说清楚模型会把残缺的顶部当作完整画面(对齐 run_shell
            // `[host] output truncated...` 先例)。
            let trunc_note = if truncated {
                // 已到上限时不再给「更大 tail_kb」指引——重读会被 clamp
                // 回同一窗口,指引在那情形下是死路(2026-09-22 发版
                // review R2)。
                if tail_kb < MAX_TAIL_KB {
                    if zh {
                        format!(";快照超过 {tail_kb} KB,顶部内容已省略(可用更大的 tail_kb 重读)")
                    } else {
                        format!(";snapshot exceeds {tail_kb} KB, top content omitted (re-read with a larger tail_kb)")
                    }
                } else if zh {
                    format!(";快照超过 {tail_kb} KB,顶部内容已省略(tail_kb 已到上限)")
                } else {
                    format!(";snapshot exceeds {tail_kb} KB, top content omitted (tail_kb already at its cap)")
                }
            } else {
                String::new()
            };
            ToolResult {
                output: if zh {
                    format!(
                        "[host] 该 tab 正在运行全屏 TUI —— 以下为实时画面快照\
                         (光标 row={} col={},画面 {}x{};读取后画面可能已变化{}):\n{}",
                        snap.cursor_row,
                        snap.cursor_col,
                        snap.rows,
                        snap.cols,
                        trunc_note,
                        scrub_result.text
                    )
                } else {
                    format!(
                        "[host] this tab is running a full-screen TUI — live screen snapshot below \
                         (cursor row={} col={}, screen {}x{}; the screen may have changed since \
                         this read{}):\n{}",
                        snap.cursor_row,
                        snap.cursor_col,
                        snap.rows,
                        snap.cols,
                        trunc_note,
                        scrub_result.text
                    )
                },
                metadata: Some(json!({
                    "hadRedactions": scrub_result.had_redactions,
                    "redactions": scrub_result.redactions,
                    "inAltScreen": true,
                    "alive": alive,
                    "truncated": truncated,
                    "cursor": { "row": snap.cursor_row, "col": snap.cursor_col },
                    "screen": { "rows": snap.rows, "cols": snap.cols },
                })),
            }
        } else if is_empty {
            ToolResult {
                output: "[host] no output captured for this tab yet.".to_string(),
                metadata: Some(json!({ "inAltScreen": false, "alive": alive })),
            }
        } else if !tail_changed {
            // P0-3(2026-09-22):非 TUI tail 指纹去重 —— buffer 自本会话上次
            // 读取以来没有变化时只回一行提示,不再重发整段 tail(每次重发
            // 都是一次完整 LLM round-trip 的上下文开销)。
            ToolResult {
                output: if zh {
                    "[host] 输出与上次读取一致(该 tab 无新输出)".to_string()
                } else {
                    "[host] output unchanged since last read (no new output for this tab)"
                        .to_string()
                },
                metadata: Some(json!({
                    "inAltScreen": false,
                    "alive": alive,
                    "unchanged": true,
                })),
            }
        } else {
            // The snapshot path has no `ever_truncated` info: truncated ==
            // the buffer held more than the requested tail.
            let truncated = buf.len() > max_bytes;
            let text = crate::pty::history::tail_text(&buf, max_bytes);

            // ── Privacy gate: scrub BEFORE the text reaches the LLM ──
            let level = if self.strict_scrub {
                ScrubLevel::Strict
            } else {
                *self.scrub_level.lock().await
            };
            let scrub_result = scrub_text(&text, level);

            // 截断标记进 output 文本本身(metadata 模型看不到)。这条
            // 路径丢的是更早的滚动历史,措辞与 alt 快照的「顶部」区分。
            let output = if truncated {
                // 到上限时不给「更大 tail_kb」指引(同 alt 路径,2026-09-22
                // 发版 review R2)。
                let hint = if tail_kb < MAX_TAIL_KB {
                    if zh {
                        "(可用更大的 tail_kb 重读)"
                    } else {
                        "(re-read with a larger tail_kb)"
                    }
                } else if zh {
                    "(tail_kb 已到上限)"
                } else {
                    "(tail_kb already at its cap)"
                };
                if zh {
                    format!(
                        "[host] 输出超过 {tail_kb} KB,更早的滚动历史已省略{hint}:\n{}",
                        scrub_result.text
                    )
                } else {
                    format!(
                        "[host] output exceeds {tail_kb} KB, earlier scrollback omitted{hint}:\n{}",
                        scrub_result.text
                    )
                }
            } else {
                scrub_result.text
            };

            ToolResult {
                output,
                metadata: Some(json!({
                    "hadRedactions": scrub_result.had_redactions,
                    "redactions": scrub_result.redactions,
                    "inAltScreen": false,
                    "alive": alive,
                    "truncated": truncated,
                })),
            }
        };

        Ok(with_local_agy_metadata(result, touched_local_agy))
    }
}

type TerminalListSample = (
    crate::agents::instance::InstanceIdentity,
    i32,
    (
        crate::agents::running::FgMatch,
        Vec<(i32, i32, Vec<String>, Vec<String>, Vec<String>, u64)>,
    ),
);

fn native_list_sample(
    fd: &crate::pty::writer_store::FgDetectFd,
    catalog: &crate::agents::catalog::Catalog,
    rows: &[crate::agents::running::ProcRow],
) -> Option<TerminalListSample> {
    use crate::agents::running::terminal_list_evidence;
    let shell = fd.shell_pid().and_then(|p| i32::try_from(p).ok())?;

    #[cfg(unix)]
    let identity = crate::agents::instance::foreground_instance_for_fd(fd)?;
    #[cfg(not(any(unix, windows)))]
    return None;
    #[cfg(any(unix, windows))]
    {
        #[cfg(unix)]
        if identity.pid <= 0 || identity.started_at == 0 {
            return None;
        }
        #[cfg(unix)]
        let raw_pgid = nix::unistd::tcgetpgrp(fd.as_fd()).ok()?.as_raw();
        #[cfg(unix)]
        let pgid = identity.pid;
        #[cfg(windows)]
        let pgid = shell;
        let evidence = terminal_list_evidence(cfg!(windows), pgid, shell, rows, catalog)?;
        #[cfg(unix)]
        if nix::unistd::tcgetpgrp(fd.as_fd()).ok()?.as_raw() != raw_pgid
            || crate::agents::instance::foreground_instance_for_fd(fd)? != identity
        {
            return None;
        }
        #[cfg(windows)]
        let identity = crate::agents::instance::InstanceIdentity {
            pid: shell,
            started_at: evidence.1.iter().find(|entry| entry.0 == shell)?.5,
        };
        Some((identity, pgid, evidence))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TabFgAgyProbe {
    IsAgy,
    NonAgy,
    NoPty,
    Indeterminate,
}

fn registry_marks_tab_as_agy(
    state_registry: Option<&crate::agents::state_registry::AgentStateRegistry>,
    tab_id: &str,
) -> bool {
    state_registry.is_some_and(|reg| {
        reg.lock()
            .get(tab_id)
            .is_some_and(|entry| entry.agent_id == crate::agents::catalog::ANTIGRAVITY_CLI_ID)
    })
}

pub(crate) fn with_local_agy_metadata(mut result: ToolResult, local_agy: bool) -> ToolResult {
    if local_agy {
        match result.metadata.as_mut() {
            Some(Value::Object(map)) => {
                map.insert("localAgy".to_string(), json!(true));
            }
            _ => {
                result.metadata = Some(json!({ "localAgy": true }));
            }
        }
    }
    result
}

pub(crate) fn native_tab_fg_agy_probe(
    fd: &crate::pty::writer_store::FgDetectFd,
    catalog: &crate::agents::catalog::Catalog,
    rows: &[crate::agents::running::ProcRow],
) -> TabFgAgyProbe {
    use crate::agents::running::{terminal_list_probe, FgMatch, TerminalListProbe};
    if !fd.is_real_pty_fd() {
        return TabFgAgyProbe::NoPty;
    }
    let Some(shell) = fd.shell_pid().and_then(|p| i32::try_from(p).ok()) else {
        return TabFgAgyProbe::Indeterminate;
    };

    #[cfg(unix)]
    let pgid = {
        let Some(identity) = crate::agents::instance::foreground_instance_for_fd(fd) else {
            return TabFgAgyProbe::Indeterminate;
        };
        if identity.pid <= 0 {
            return TabFgAgyProbe::Indeterminate;
        }
        identity.pid
    };
    #[cfg(windows)]
    let pgid = shell;
    #[cfg(not(any(unix, windows)))]
    return TabFgAgyProbe::Indeterminate;

    #[cfg(any(unix, windows))]
    match terminal_list_probe(cfg!(windows), pgid, shell, rows, catalog) {
        TerminalListProbe::AntigravityExcluded => TabFgAgyProbe::IsAgy,
        TerminalListProbe::Verified(FgMatch::Agent(agent), _)
            if agent.agent_id == crate::agents::catalog::ANTIGRAVITY_CLI_ID =>
        {
            TabFgAgyProbe::IsAgy
        }
        TerminalListProbe::Verified(_, _) => TabFgAgyProbe::NonAgy,
        TerminalListProbe::Unavailable => TabFgAgyProbe::Indeterminate,
    }
}

fn local_tab_agy_probe_matches_with(
    tab_id: &str,
    writers: &crate::pty::writer_store::TerminalWriterStore,
    catalog: &crate::agents::catalog::Catalog,
    state_registry: Option<&crate::agents::state_registry::AgentStateRegistry>,
    snapshot: impl Fn() -> Vec<crate::agents::running::ProcRow>,
    probe: impl Fn(
        &crate::pty::writer_store::FgDetectFd,
        &crate::agents::catalog::Catalog,
        &[crate::agents::running::ProcRow],
    ) -> TabFgAgyProbe,
    include_indeterminate: bool,
) -> bool {
    use std::sync::atomic::Ordering;
    if registry_marks_tab_as_agy(state_registry, tab_id) {
        return true;
    }
    let Some((domain, writer, alive, fd)) = writers.write_domain(tab_id) else {
        return false;
    };
    if !alive.load(Ordering::SeqCst) {
        return false;
    }
    let first_rows = snapshot();
    match probe(&fd, catalog, &first_rows) {
        TabFgAgyProbe::IsAgy => return true,
        TabFgAgyProbe::Indeterminate if include_indeterminate => return true,
        TabFgAgyProbe::NoPty => return false,
        TabFgAgyProbe::NonAgy | TabFgAgyProbe::Indeterminate => {}
    }
    let second_rows = snapshot();
    match probe(&fd, catalog, &second_rows) {
        TabFgAgyProbe::IsAgy => return true,
        TabFgAgyProbe::Indeterminate if include_indeterminate => return true,
        TabFgAgyProbe::NoPty => return false,
        TabFgAgyProbe::NonAgy | TabFgAgyProbe::Indeterminate => {}
    }
    if writers.try_matches_current_writer(tab_id, &domain, &writer) != Some(true) {
        if let Some((_, _, current_alive, current_fd)) = writers.write_domain(tab_id) {
            if current_alive.load(Ordering::SeqCst) {
                for _ in 0..2 {
                    let current_rows = snapshot();
                    match probe(&current_fd, catalog, &current_rows) {
                        TabFgAgyProbe::IsAgy => return true,
                        TabFgAgyProbe::Indeterminate if include_indeterminate => return true,
                        TabFgAgyProbe::NoPty => break,
                        TabFgAgyProbe::NonAgy | TabFgAgyProbe::Indeterminate => {}
                    }
                }
            }
        }
    }
    registry_marks_tab_as_agy(state_registry, tab_id)
}

pub(crate) fn is_local_tab_agy_excluded_with(
    tab_id: &str,
    writers: &crate::pty::writer_store::TerminalWriterStore,
    catalog: &crate::agents::catalog::Catalog,
    state_registry: Option<&crate::agents::state_registry::AgentStateRegistry>,
    snapshot: impl Fn() -> Vec<crate::agents::running::ProcRow>,
    probe: impl Fn(
        &crate::pty::writer_store::FgDetectFd,
        &crate::agents::catalog::Catalog,
        &[crate::agents::running::ProcRow],
    ) -> TabFgAgyProbe,
) -> bool {
    local_tab_agy_probe_matches_with(
        tab_id,
        writers,
        catalog,
        state_registry,
        snapshot,
        probe,
        true,
    )
}

pub(crate) fn is_local_tab_detected_as_agy_with(
    tab_id: &str,
    writers: &crate::pty::writer_store::TerminalWriterStore,
    catalog: &crate::agents::catalog::Catalog,
    state_registry: Option<&crate::agents::state_registry::AgentStateRegistry>,
    snapshot: impl Fn() -> Vec<crate::agents::running::ProcRow>,
    probe: impl Fn(
        &crate::pty::writer_store::FgDetectFd,
        &crate::agents::catalog::Catalog,
        &[crate::agents::running::ProcRow],
    ) -> TabFgAgyProbe,
) -> bool {
    local_tab_agy_probe_matches_with(
        tab_id,
        writers,
        catalog,
        state_registry,
        snapshot,
        probe,
        false,
    )
}

pub(crate) async fn is_local_tab_agy_excluded_with_runner(
    tab_id: &str,
    writers: &crate::pty::writer_store::TerminalWriterStore,
    catalog: &Arc<crate::agents::catalog::Catalog>,
    state_registry: Option<&crate::agents::state_registry::AgentStateRegistry>,
    snapshot: fn() -> Vec<crate::agents::running::ProcRow>,
    probe: fn(
        &crate::pty::writer_store::FgDetectFd,
        &crate::agents::catalog::Catalog,
        &[crate::agents::running::ProcRow],
    ) -> TabFgAgyProbe,
) -> Result<bool, ToolError> {
    if registry_marks_tab_as_agy(state_registry, tab_id) {
        return Ok(true);
    }
    let tab_id = tab_id.to_string();
    let writers = writers.clone();
    let catalog = catalog.clone();
    let state_registry = state_registry.cloned();
    tokio::task::spawn_blocking(move || {
        is_local_tab_agy_excluded_with(
            &tab_id,
            &writers,
            &catalog,
            state_registry.as_ref(),
            snapshot,
            probe,
        )
    })
    .await
    .map_err(|e| ToolError::Execution(e.to_string()))
}

pub(crate) async fn is_local_tab_detected_as_agy_with_runner(
    tab_id: &str,
    writers: &crate::pty::writer_store::TerminalWriterStore,
    catalog: &Arc<crate::agents::catalog::Catalog>,
    state_registry: Option<&crate::agents::state_registry::AgentStateRegistry>,
    snapshot: fn() -> Vec<crate::agents::running::ProcRow>,
    probe: fn(
        &crate::pty::writer_store::FgDetectFd,
        &crate::agents::catalog::Catalog,
        &[crate::agents::running::ProcRow],
    ) -> TabFgAgyProbe,
) -> bool {
    if registry_marks_tab_as_agy(state_registry, tab_id) {
        return true;
    }
    let tab_id = tab_id.to_string();
    let writers = writers.clone();
    let catalog = catalog.clone();
    let state_registry = state_registry.cloned();
    tokio::task::spawn_blocking(move || {
        is_local_tab_detected_as_agy_with(
            &tab_id,
            &writers,
            &catalog,
            state_registry.as_ref(),
            snapshot,
            probe,
        )
    })
    .await
    .unwrap_or(false)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn render_terminal_list(
    store: TerminalHistoryStore,
    writers: crate::pty::writer_store::TerminalWriterStore,
    catalog: Arc<crate::agents::catalog::Catalog>,
    grants: crate::llm::control_grants::ControlGrantStore,
    allowed: Option<std::collections::HashSet<String>>,
    allow_local_agy: bool,
    state_registry: Option<crate::agents::state_registry::AgentStateRegistry>,
    snapshot: impl Fn() -> Vec<crate::agents::running::ProcRow>,
    sample: impl Fn(
        &str,
        &crate::pty::writer_store::FgDetectFd,
        &[crate::agents::running::ProcRow],
    ) -> Option<TerminalListSample>,
    process_cwd: impl Fn(crate::agents::instance::InstanceIdentity) -> Option<String>,
) -> String {
    render_terminal_list_with_flags(
        store,
        writers,
        catalog,
        grants,
        allowed,
        allow_local_agy,
        state_registry,
        snapshot,
        sample,
        process_cwd,
    )
    .0
}

#[allow(clippy::too_many_arguments)]
fn render_terminal_list_with_flags(
    store: TerminalHistoryStore,
    writers: crate::pty::writer_store::TerminalWriterStore,
    catalog: Arc<crate::agents::catalog::Catalog>,
    grants: crate::llm::control_grants::ControlGrantStore,
    allowed: Option<std::collections::HashSet<String>>,
    allow_local_agy: bool,
    state_registry: Option<crate::agents::state_registry::AgentStateRegistry>,
    snapshot: impl Fn() -> Vec<crate::agents::running::ProcRow>,
    sample: impl Fn(
        &str,
        &crate::pty::writer_store::FgDetectFd,
        &[crate::agents::running::ProcRow],
    ) -> Option<TerminalListSample>,
    process_cwd: impl Fn(crate::agents::instance::InstanceIdentity) -> Option<String>,
) -> (String, bool) {
    use crate::agents::running::FgMatch;
    use std::sync::atomic::Ordering;
    let entries: Vec<_> = {
        let map = store.lock().unwrap_or_else(|e| e.into_inner());
        map.iter()
            .filter(|(id, _)| allowed.as_ref().is_none_or(|scope| scope.contains(*id)))
            .filter(|(id, _)| {
                allow_local_agy || !registry_marks_tab_as_agy(state_registry.as_ref(), id)
            })
            .map(|(id, entry)| (id.clone(), entry.clone()))
            .collect()
    };
    let mut visible = Vec::new();
    let mut candidates = Vec::new();
    let first_rows = snapshot();
    for (id, entry) in entries {
        let Some((domain, writer, alive, fd)) = writers.write_domain(&id) else {
            continue;
        };
        let history_alive = entry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .alive
            .clone();
        if !Arc::ptr_eq(&alive, &history_alive) || !alive.load(Ordering::SeqCst) {
            continue;
        }
        let Some(before) = sample(&id, &fd, &first_rows) else {
            continue;
        };
        candidates.push((id, entry, domain, writer, alive, fd, before));
    }
    let second_rows = snapshot();
    for (id, entry, domain, writer, alive, fd, before) in candidates {
        let Some(after) = sample(&id, &fd, &second_rows) else {
            continue;
        };
        if before != after
            || writers.try_matches_current_writer(&id, &domain, &writer) != Some(true)
        {
            continue;
        }
        let owner = match &after.2 .0 {
            FgMatch::Agent(agent)
                if catalog.supports_programmatic_input(&agent.agent_id)
                    || (allow_local_agy
                        && agent.agent_id == crate::agents::catalog::ANTIGRAVITY_CLI_ID) =>
            {
                let Some(row) = after.2 .1.iter().find(|row| row.0 == agent.pid) else {
                    continue;
                };
                crate::agents::instance::InstanceIdentity {
                    pid: row.0,
                    started_at: row.5,
                }
            }
            FgMatch::NoAgent => after.0,
            _ => continue,
        };
        let cwd = process_cwd(owner);
        if writers.try_matches_current_writer(&id, &domain, &writer) != Some(true) {
            continue;
        }
        let current_entry = store
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned();
        if !current_entry
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &entry))
            || !alive.load(Ordering::SeqCst)
        {
            continue;
        }
        let agent = match after.2 .0 {
            FgMatch::Agent(agent)
                if catalog.supports_programmatic_input(&agent.agent_id)
                    || (allow_local_agy
                        && agent.agent_id == crate::agents::catalog::ANTIGRAVITY_CLI_ID) =>
            {
                Some(agent)
            }
            FgMatch::Agent(_) => continue,
            FgMatch::NoAgent => None,
            FgMatch::Unknown(_) => continue,
        };
        let read_only = agent
            .as_ref()
            .is_some_and(|a| a.agent_id == crate::agents::catalog::ANTIGRAVITY_CLI_ID);
        let granted = !read_only
            && agent.as_ref().is_some_and(|agent| {
                crate::llm::control_grants::is_granted(&grants, &id, &agent.agent_id, agent.pid)
            });
        let row = crate::llm::driving_roster::RosterRow {
            tab_id: id.clone(),
            agent,
            granted,
            read_only,
        };
        visible.push((id, cwd, row));
    }
    visible.sort_by(|a, b| a.0.cmp(&b.0));
    if visible.is_empty() {
        return (
            "[host] no terminal tabs are currently visible.".to_string(),
            false,
        );
    }
    let mut has_local_agy = false;
    let mut out = String::from("terminal tabs:\n");
    for (i, (id, cwd, row)) in visible.iter().enumerate() {
        if row.read_only {
            has_local_agy = true;
        }
        out.push_str(&format!(
            "{}. tab_id={} cwd={} status=alive{}\n",
            i + 1,
            id,
            cwd.as_deref().unwrap_or("(unknown)"),
            crate::llm::driving_roster::fg_suffix(row)
        ));
    }
    (out, has_local_agy)
}

const NO_VISIBLE_TABS_MSG: &str = "[host] no terminal tabs are currently visible.";

impl TerminalReadTool {
    fn render_remote_list(&self, device_id: Option<&str>, local_level: ScrubLevel) -> String {
        use crate::remote::peer_protocol::PeerAccessMode;
        let Some(bridge) = super::effective_remote_bridge(self.remote_bridge.as_deref()) else {
            return String::new();
        };
        let mut entries: Vec<_> = bridge
            .list_agents(device_id)
            .into_iter()
            .filter(|r| {
                r.state != crate::agents::state_registry::AgentRunState::Exited
                    && r.agent_id != crate::agents::catalog::ANTIGRAVITY_CLI_ID
                    && r.access_mode != PeerAccessMode::Off
            })
            .filter(|r| {
                self.allowed_tabs
                    .as_ref()
                    .is_none_or(|tabs| tabs.contains(&r.pane_id))
            })
            .collect();
        if entries.is_empty() {
            return String::new();
        }
        entries.sort_by(|a, b| {
            a.device_id
                .cmp(&b.device_id)
                .then(a.pane_id.cmp(&b.pane_id))
        });
        let mut out = String::from("remote collaborative agents:\n");
        for (i, r) in entries.iter().enumerate() {
            let dev_name = super::clean_remote_device_name(
                &r.device_name,
                &r.device_id,
                self.strict_scrub,
                local_level,
            );
            let cwd = r
                .cwd
                .as_deref()
                .map(|c| super::scrub_remote_single_line(c, self.strict_scrub, local_level))
                .filter(|c| !c.is_empty());
            out.push_str(&format!(
                "{}. device={} (device_id={}) tab_id={} cwd={} status={} fg={} access={}\n",
                i + 1,
                dev_name,
                r.device_id,
                r.pane_id,
                cwd.as_deref().unwrap_or("(unknown)"),
                r.state.as_str(),
                r.agent_id,
                super::peer_access_mode_str(r.access_mode),
            ));
        }
        out
    }
}

fn merge_local_and_remote_list(
    include_local: bool,
    local_out: &str,
    remote_section: &str,
) -> String {
    let local_empty = !include_local || local_out.is_empty() || local_out == NO_VISIBLE_TABS_MSG;
    if remote_section.is_empty() {
        if local_empty {
            return NO_VISIBLE_TABS_MSG.to_string();
        }
        return local_out.to_string();
    }
    if local_empty {
        return remote_section.to_string();
    }
    format!("{local_out}\n{remote_section}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::tool_registry::dummy_abort_rx;
    use crate::pty::{new_terminal_history_store, TerminalHistoryEntry};
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    fn make_tool(store: TerminalHistoryStore, conversation_id: &str) -> TerminalReadTool {
        TerminalReadTool {
            store,
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Strict)),
            writers: crate::pty::writer_store::TerminalWriterStore::new(),
            grants: crate::llm::control_grants::new_control_grant_store(),
            catalog: std::sync::Arc::new(crate::agents::catalog::load_catalog_from(None)),
            conversation_id: conversation_id.to_string(),
            allowed_tabs: None,
            remote_bridge: None,
            strict_scrub: false,
            allow_local_agy: true,
            state_registry: None,
        }
    }

    fn make_tool_with_tab(fed: &[&[u8]]) -> TerminalReadTool {
        let store = new_terminal_history_store();
        let mut e = TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
        for c in fed {
            e.feed(c);
        }
        store
            .lock()
            .unwrap()
            .insert("tab-1".to_string(), Arc::new(std::sync::Mutex::new(e)));
        make_tool(store, "conv-test")
    }

    fn attach_writer(tool: &TerminalReadTool, id: &str) {
        let alive = tool.store.lock().unwrap_or_else(|e| e.into_inner())[id]
            .lock()
            .unwrap()
            .alive
            .clone();
        tool.writers.insert(
            id.into(),
            crate::pty::writer_store::WriterEntry {
                writer: Arc::new(parking_lot::Mutex::new(Box::new(std::io::sink()))),
                alive,
                fg_fd: crate::pty::writer_store::FgDetectFd::for_test(),
                domain: crate::pty::pane_writer::PaneWriteDomain::new(),
            },
        );
    }

    fn test_list(tool: &TerminalReadTool) -> String {
        render_terminal_list(
            tool.store.clone(),
            tool.writers.clone(),
            tool.catalog.clone(),
            tool.grants.clone(),
            tool.allowed_tabs.clone(),
            true,
            tool.state_registry.clone(),
            Vec::new,
            |_, _, _| {
                Some((
                    crate::agents::instance::InstanceIdentity {
                        pid: 1,
                        started_at: 1,
                    },
                    1,
                    (crate::agents::running::FgMatch::NoAgent, vec![]),
                ))
            },
            |_| Some("/sampled-owner".into()),
        )
    }

    #[test]
    fn list_does_not_project_transcript_owned_cwd_or_alt_screen() {
        let tool = make_tool_with_tab(&[b"\x1b[?1049h"]);
        tool.store.lock().unwrap()["tab-1"]
            .lock()
            .unwrap()
            .set_cwd("/stale-history".into());
        attach_writer(&tool, "tab-1");
        let output = test_list(&tool);
        assert!(output.contains("/sampled-owner"), "{output}");
        assert!(!output.contains("/stale-history"), "{output}");
        assert!(!output.contains("in-tui"), "{output}");
    }

    #[tokio::test]
    async fn scoped_list_includes_local_agy_as_read_only_and_allows_screen_read() {
        let tool = make_tool_with_tab(&[]);
        let alive = Arc::new(AtomicBool::new(true));
        let mut agy_entry = TerminalHistoryEntry::new(alive);
        agy_entry.feed(b"\x1b[?1049hagy live output");
        tool.store
            .lock()
            .unwrap()
            .insert("private".into(), Arc::new(std::sync::Mutex::new(agy_entry)));
        attach_writer(&tool, "tab-1");
        attach_writer(&tool, "private");
        crate::llm::control_grants::grant(&tool.grants, "private", "antigravity-cli".into(), 2);
        let count = std::cell::Cell::new(0);
        let scope = Some(std::collections::HashSet::from([
            "private".into(),
            "tab-1".into(),
        ]));
        let sample = |id: &str,
                      _: &crate::pty::writer_store::FgDetectFd,
                      _: &[crate::agents::running::ProcRow]| {
            let (outcome, rows) = if id == "private" {
                (
                    crate::agents::running::FgMatch::Agent(crate::agents::running::RunningAgent {
                        agent_id: "antigravity-cli".into(),
                        pid: 2,
                    }),
                    vec![(2, 1, vec!["agy".into()], vec![], vec![], 1)],
                )
            } else {
                (crate::agents::running::FgMatch::NoAgent, vec![])
            };
            Some((
                crate::agents::instance::InstanceIdentity {
                    pid: 1,
                    started_at: 1,
                },
                1,
                (outcome, rows),
            ))
        };
        let output = render_terminal_list(
            tool.store.clone(),
            tool.writers.clone(),
            tool.catalog.clone(),
            tool.grants.clone(),
            scope.clone(),
            true,
            tool.state_registry.clone(),
            || {
                count.set(count.get() + 1);
                Vec::new()
            },
            sample,
            |_| Some("/sampled-owner".into()),
        );
        assert!(output.contains("tab-1"), "{output}");
        assert!(
            output.contains("tab_id=private")
                && output.contains("fg=antigravity-cli(pid=2,read_only)"),
            "{output}"
        );
        assert!(!output.contains("granted"), "{output}");
        assert_eq!(count.get(), 2);

        // allow_local_agy = false（IM / Remote SPA 入口）时清单仍隐藏本地 AGY tab
        let restricted = render_terminal_list(
            tool.store.clone(),
            tool.writers.clone(),
            tool.catalog.clone(),
            tool.grants.clone(),
            scope,
            false,
            tool.state_registry.clone(),
            Vec::new,
            sample,
            |_| Some("/sampled-owner".into()),
        );
        assert!(restricted.contains("tab-1"), "{restricted}");
        assert!(!restricted.contains("private"), "{restricted}");

        let screen = tool
            .execute(json!({"tab_id": "private"}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap();
        assert!(
            screen.output.contains("agy live output"),
            "{}",
            screen.output
        );
    }

    #[test]
    fn list_projection_rejects_changed_evidence_and_replaced_writer() {
        let tool = make_tool_with_tab(&[]);
        attach_writer(&tool, "tab-1");
        let count = std::cell::Cell::new(0);
        let render = |replace: bool| {
            count.set(0);
            render_terminal_list(
                tool.store.clone(),
                tool.writers.clone(),
                tool.catalog.clone(),
                tool.grants.clone(),
                None,
                true,
                tool.state_registry.clone(),
                Vec::new,
                |id, _, _| {
                    let n = count.get();
                    count.set(n + 1);
                    if replace && n == 1 {
                        tool.writers.remove(id);
                    }
                    Some((
                        crate::agents::instance::InstanceIdentity {
                            pid: 1,
                            started_at: if !replace && n == 1 { 2 } else { 1 },
                        },
                        1,
                        (crate::agents::running::FgMatch::NoAgent, vec![]),
                    ))
                },
                |_| Some("/sampled-owner".into()),
            )
        };
        assert!(!render(false).contains("tab-1"));
        assert!(!render(true).contains("tab-1"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_plain_pty_list_uses_process_cwd() {
        struct ChildGuard(Box<dyn portable_pty::Child + Send + Sync>);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .unwrap();
        let mut cmd = portable_pty::CommandBuilder::new("/bin/cat");
        cmd.env_clear();
        cmd.cwd(dir.path());
        let child = ChildGuard(pair.slave.spawn_command(cmd).unwrap());
        let pid = child.0.process_id().unwrap();
        drop(pair.slave);
        let fd =
            crate::pty::writer_store::dup_master_fd_for_shell(&*pair.master, Some(pid)).unwrap();
        let writer = pair.master.take_writer().unwrap();
        let tool = make_tool_with_tab(&[]);
        let alive = tool.store.lock().unwrap()["tab-1"]
            .lock()
            .unwrap()
            .alive
            .clone();
        tool.writers.insert(
            "tab-1".into(),
            crate::pty::writer_store::WriterEntry {
                writer: Arc::new(parking_lot::Mutex::new(writer)),
                alive,
                fg_fd: fd,
                domain: crate::pty::pane_writer::PaneWriteDomain::new(),
            },
        );
        let output = tool
            .execute(json!({}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap()
            .output;
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        assert!(output.contains("tab-1"), "{output}");
        assert!(output.contains(cwd.to_str().unwrap()), "{output}");
    }

    #[tokio::test]
    async fn list_hides_unverified_session_metadata() {
        let tool = make_tool_with_tab(&[b"synthetic output\n"]);
        crate::pty::get_history_entry(&tool.store, "tab-1")
            .unwrap()
            .lock()
            .unwrap()
            .set_cwd("/synthetic-private".to_string());
        let result = tool
            .execute(json!({}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap();
        assert!(!result.output.contains("tab-1"), "{}", result.output);
        assert!(
            !result.output.contains("synthetic-private"),
            "{}",
            result.output
        );
    }

    #[tokio::test]
    async fn poisoned_store_lock_still_serves_tab_list() {
        // 2026-09-11 事故回归:vt100 panic 曾毒化 store,terminal_read
        // 永久报 "poisoned lock" 直到进程重启。现在取内层值继续读。
        let tool = make_tool_with_tab(&[b"hello\n"]);
        attach_writer(&tool, "tab-1");
        let store = tool.store.clone();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _g = store.lock().unwrap();
            panic!("simulated unrelated panic while holding the store lock");
        }));
        assert!(store.is_poisoned(), "fixture must actually poison the lock");
        let output = test_list(&tool);
        assert!(output.contains("tab-1"), "{output}");
    }

    #[tokio::test]
    async fn poisoned_store_lock_still_serves_tab_read() {
        // 同事故回归,read 路径(2026-09-11 review 补测:此前只覆盖
        // 清单路径)。
        let tool = make_tool_with_tab(&[b"hello tail\n"]);
        let store = tool.store.clone();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _g = store.lock().unwrap();
            panic!("simulated unrelated panic while holding the store lock");
        }));
        assert!(store.is_poisoned(), "fixture must actually poison the lock");
        let r = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(r.output.contains("hello tail"), "{}", r.output);
    }

    /// Task 9(2026-10-19,spec §5.3):peer 回合的 agent 圈定 ——
    /// 清单按圈定过滤;圈定外 tab 的读取硬拒(TargetNotFound);
    /// 圈定内照常(不过度拦截)。
    #[tokio::test]
    async fn allowed_tabs_scopes_list_and_blocks_foreign_read() {
        let mut tool = make_tool_with_tab(&[b"hello\n"]);
        tool.allowed_tabs = Some(std::collections::HashSet::from(["tab-9".to_string()]));
        let list = tool
            .execute(serde_json::json!({}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .unwrap();
        assert!(!list.output.contains("tab-1"), "清单必须按圈定过滤");
        let read = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(
            matches!(read, Err(ToolError::TargetNotFound(_))),
            "圈定外读取必须拒"
        );
        attach_writer(&tool, "tab-1");
        tool.allowed_tabs = Some(std::collections::HashSet::from(["tab-1".to_string()]));
        assert!(test_list(&tool).contains("tab-1"));
        let read = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(read.output.contains("hello"), "圈定内读取必须照常");
    }

    #[tokio::test]
    async fn no_args_returns_tab_list() {
        let tool = make_tool_with_tab(&[]);
        crate::pty::get_history_entry(&tool.store, "tab-1")
            .unwrap()
            .lock()
            .unwrap()
            .set_cwd("/Users/x/proj".to_string());
        attach_writer(&tool, "tab-1");
        let output = test_list(&tool);
        assert!(output.contains("tab-1"));
        assert!(output.contains("/sampled-owner"));
        assert!(!output.contains("/Users/x/proj"));
    }

    #[tokio::test]
    async fn reads_tail_and_scrubs_secrets() {
        let tool = make_tool_with_tab(&[
            b"$ export KEY=sk-ant-api03-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n".as_slice(),
            b"normal line\n",
        ]);
        let r = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(r.output.contains("normal line"));
        assert!(
            !r.output.contains("sk-ant-api03-aaaa"),
            "secret must be redacted: {}",
            r.output
        );
        assert!(
            r.output.contains("[REDACTED:anthropic-key]"),
            "must show redaction marker: {}",
            r.output
        );
        assert_eq!(
            r.metadata.unwrap()["hadRedactions"],
            serde_json::json!(true)
        );
    }

    #[tokio::test]
    async fn unknown_tab_id_errors_with_valid_list() {
        let tool = make_tool_with_tab(&[]);
        let err = tool
            .execute(
                serde_json::json!({"tab_id": "ghost"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap_err();
        // 2026-09-29:unknown tab = TargetNotFound(目标不存在),不再是
        // 笼统 Execution —— IM 文案 / 喂回模型指引据此分流。
        assert!(
            matches!(err, ToolError::TargetNotFound(_)),
            "unknown tab must be TargetNotFound: {err:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains("use terminal_read"), "{msg}");
        assert!(!msg.contains("tab-1"), "{msg}");
    }

    #[tokio::test]
    async fn empty_buffer_returns_host_marker() {
        let tool = make_tool_with_tab(&[]);
        let r = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(
            r.output.starts_with("[host]"),
            "marker expected: {}",
            r.output
        );
    }

    #[tokio::test]
    async fn alt_screen_tab_returns_host_marker() {
        let tool = make_tool_with_tab(&[b"before\n".as_slice(), b"\x1b[?1049h".as_slice()]);
        let r = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(
            r.output.starts_with("[host]"),
            "TUI marker expected: {}",
            r.output
        );
        assert_eq!(r.metadata.unwrap()["inAltScreen"], serde_json::json!(true));
    }

    #[tokio::test]
    async fn tail_kb_clamped_to_max() {
        let tool = make_tool_with_tab(&[b"x\n".as_slice()]);
        let r = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1", "tail_kb": 9999}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(r.output.contains('x'));
    }

    #[tokio::test]
    async fn tab_list_sorted_by_tab_id() {
        // Insertion order is reverse-sorted; the rendered list must be
        // sorted by tab_id regardless (HashMap iteration order is
        // unstable, so numbering must not depend on it).
        let store = new_terminal_history_store();
        for id in ["tab-b", "tab-a"] {
            store.lock().unwrap().insert(
                id.to_string(),
                Arc::new(std::sync::Mutex::new(TerminalHistoryEntry::new(Arc::new(
                    AtomicBool::new(true),
                )))),
            );
        }
        let tool = make_tool(store, "conv-test");
        attach_writer(&tool, "tab-a");
        attach_writer(&tool, "tab-b");
        let output = test_list(&tool);
        let r = ToolResult {
            output,
            metadata: None,
        };
        let a = r.output.find("tab-a").unwrap();
        let b = r.output.find("tab-b").unwrap();
        assert!(a < b, "list must be sorted by tab_id: {}", r.output);
        assert!(r.output.contains("1. tab_id=tab-a"), "{}", r.output);
        assert!(r.output.contains("2. tab_id=tab-b"), "{}", r.output);
    }

    #[tokio::test]
    async fn list_omits_fg_suffix_when_no_writer_handles() {
        // A 工作流:空 writers → 所有 tab pgid=None → 清单行不追加 fg 段
        // (增强信息缺席即「非 AI CLI」,不阻塞清单主格式)。
        let store = new_terminal_history_store();
        store.lock().unwrap().insert(
            "tab-1".to_string(),
            Arc::new(std::sync::Mutex::new(TerminalHistoryEntry::new(Arc::new(
                AtomicBool::new(true),
            )))),
        );
        let tool = make_tool(store, "conv-test");
        let result = tool
            .execute(serde_json::json!({}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .unwrap();
        assert!(!result.output.contains("tab-1"));
        assert!(
            !result.output.contains(" fg="),
            "无 writer 句柄时不得出现 fg 段"
        );
    }

    #[tokio::test]
    async fn tail_kb_zero_clamped_to_one_kb() {
        // tail_kb: 0 must behave as 1 KB (not an empty truncated
        // string).
        let tool = make_tool_with_tab(&[b"hello zero\n".as_slice()]);
        let r = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1", "tail_kb": 0}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(r.output.contains("hello zero"), "{}", r.output);
        assert_eq!(r.metadata.unwrap()["truncated"], serde_json::json!(false));
    }

    #[tokio::test]
    async fn alt_screen_tab_returns_screen_snapshot() {
        let tool = make_tool_with_tab(&[
            b"before\n".as_slice(),
            b"\x1b[?1049h".as_slice(),
            b"\x1b[1;1Hagent panel ready".as_slice(),
        ]);
        let r = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(r.output.starts_with("[host]"), "{}", r.output);
        assert!(
            r.output.contains("agent panel ready"),
            "snapshot text expected: {}",
            r.output
        );
        let m = r.metadata.unwrap();
        assert_eq!(m["inAltScreen"], serde_json::json!(true));
        assert_eq!(m["cursor"]["row"], serde_json::json!(0));
        assert_eq!(m["screen"], serde_json::json!({"rows": 24, "cols": 80}));
    }

    #[tokio::test]
    async fn alt_screen_snapshot_is_scrubbed() {
        let tool = make_tool_with_tab(&[
            b"\x1b[?1049h".as_slice(),
            b"\x1b[1;1HKEY=sk-ant-api03-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".as_slice(),
        ]);
        let r = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(
            !r.output.contains("sk-ant-api03-aaaa"),
            "secret must be redacted: {}",
            r.output
        );
        assert!(
            r.output.contains("[REDACTED:anthropic-key]"),
            "must show redaction marker: {}",
            r.output
        );
        assert_eq!(
            r.metadata.unwrap()["hadRedactions"],
            serde_json::json!(true)
        );
    }

    #[tokio::test]
    async fn alt_screen_snapshot_truncated_by_tail_kb() {
        // 24 行 × 80 列满屏 ≈ 1943 字节 > 1KB 下限,tail_kb=1 必截断。
        let screen_full = "x".repeat(80).as_str().to_string() + "\r\n";
        let chunk: String = screen_full.repeat(24);
        let tool = make_tool_with_tab(&[b"\x1b[?1049h".as_slice(), chunk.as_bytes()]);
        let r = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1", "tail_kb": 1}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert_eq!(r.metadata.unwrap()["truncated"], serde_json::json!(true));
    }

    #[tokio::test]
    async fn alt_screen_truncation_marker_in_output_text() {
        // metadata 模型看不到:截断必须写进 output 文本本身(对齐
        // run_shell `[host] output truncated...` 先例),否则模型会
        // 把残缺的顶部当作完整画面。
        let screen_full = "x".repeat(80).as_str().to_string() + "\r\n";
        let chunk: String = screen_full.repeat(24);
        let tool = make_tool_with_tab(&[b"\x1b[?1049h".as_slice(), chunk.as_bytes()]);
        let r = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1", "tail_kb": 1}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(r.output.contains("顶部内容已省略"), "{}", r.output);
        assert_eq!(r.metadata.unwrap()["truncated"], serde_json::json!(true));
    }

    #[tokio::test]
    async fn non_alt_truncation_marker_in_output_text() {
        // 非 alt 滚动历史路径:tail_kb 截断丢弃的是更早的历史,措辞
        // 与 alt 快照区分(那边丢的是画面顶部)。
        let big = "y".repeat(100).as_str().to_string() + "\n";
        let chunk: String = big.repeat(20); // ≈ 2020 字节 > 1KB
        let tool = make_tool_with_tab(&[chunk.as_bytes()]);
        let r = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1", "tail_kb": 1}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(r.output.contains("[host]"), "marker expected: {}", r.output);
        assert!(r.output.contains("更早的滚动历史已省略"), "{}", r.output);
        assert_eq!(r.metadata.unwrap()["truncated"], serde_json::json!(true));
    }

    #[tokio::test]
    async fn alt_screen_identical_snapshot_deduped() {
        // 同一画面反复全量重发 = 烧 token 与每轮工具预算:第二次
        // 读取文本一致时只回一行「一致」提示,不再发整屏。
        let tool = make_tool_with_tab(&[
            b"\x1b[?1049h".as_slice(),
            b"\x1b[1;1Hagent panel ready".as_slice(),
        ]);
        let first = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(
            first.output.contains("agent panel ready"),
            "{}",
            first.output
        );
        let second = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(
            second.output.contains("画面与上次读取一致"),
            "dedup marker expected: {}",
            second.output
        );
        assert!(
            !second.output.contains("agent panel ready"),
            "full snapshot must not be re-sent: {}",
            second.output
        );
        assert_eq!(
            second.metadata.unwrap()["unchanged"],
            serde_json::json!(true)
        );
    }

    #[tokio::test]
    async fn alt_screen_dedup_scoped_per_conversation() {
        // 复审修复(2026-08-17):去重指纹曾存于 app 级共享 entry ——
        // 会话 A 读过画面后,会话 B(同一 tab,新聊天)只拿到「画面
        // 一致」标记,永远看不到画面。按 conversation_id 分键后:
        // 不同会话首次读取都必须拿到全量快照;同一会话重读仍去重。
        let tool_a = make_tool_with_tab(&[
            b"\x1b[?1049h".as_slice(),
            b"\x1b[1;1Hagent panel ready".as_slice(),
        ]);
        // 第二个工具实例:同一 store(同一 tab),不同 conversation_id。
        let tool_b = make_tool(tool_a.store.clone(), "conv-other");
        let first_a = tool_a
            .execute(
                serde_json::json!({"tab_id": "tab-1"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(
            first_a.output.contains("agent panel ready"),
            "{}",
            first_a.output
        );
        let first_b = tool_b
            .execute(
                serde_json::json!({"tab_id": "tab-1"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(
            first_b.output.contains("agent panel ready"),
            "different conversation must receive the full snapshot, not the dedup marker: {}",
            first_b.output
        );
        assert!(
            !first_b.output.contains("画面与上次读取一致"),
            "different conversation must not be deduped by conv-a's read: {}",
            first_b.output
        );
        // 同一会话重读同一画面:各自仍去重。
        let second_a = tool_a
            .execute(
                serde_json::json!({"tab_id": "tab-1"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(
            second_a.output.contains("画面与上次读取一致"),
            "{}",
            second_a.output
        );
        let second_b = tool_b
            .execute(
                serde_json::json!({"tab_id": "tab-1"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(
            second_b.output.contains("画面与上次读取一致"),
            "{}",
            second_b.output
        );
    }

    #[tokio::test]
    async fn alt_screen_dedup_reports_current_cursor() {
        // 光标移动但文本一致:仍去重,且提示行里的光标是最新值。
        let tool = make_tool_with_tab(&[
            b"\x1b[?1049h".as_slice(),
            b"\x1b[1;1Hagent panel ready".as_slice(),
        ]);
        tool.execute(
            serde_json::json!({"tab_id": "tab-1"}),
            dummy_abort_rx(),
            Locale::ZhCn,
        )
        .await
        .unwrap();
        crate::pty::get_history_entry(&tool.store, "tab-1")
            .unwrap()
            .lock()
            .unwrap()
            .feed(b"\x1b[5;10H");
        let r = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(r.output.contains("画面与上次读取一致"), "{}", r.output);
        assert!(
            r.output.contains("row=4 col=9"),
            "latest cursor expected: {}",
            r.output
        );
    }

    #[tokio::test]
    async fn alt_screen_changed_snapshot_sent_in_full_again() {
        // 文本变化后必须恢复全量快照(去重只在「一致」时生效)。
        let tool = make_tool_with_tab(&[
            b"\x1b[?1049h".as_slice(),
            b"\x1b[1;1Hagent panel ready".as_slice(),
        ]);
        tool.execute(
            serde_json::json!({"tab_id": "tab-1"}),
            dummy_abort_rx(),
            Locale::ZhCn,
        )
        .await
        .unwrap();
        crate::pty::get_history_entry(&tool.store, "tab-1")
            .unwrap()
            .lock()
            .unwrap()
            .feed(b"\x1b[2;1Hnew line appeared");
        let r = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(r.output.contains("new line appeared"), "{}", r.output);
        assert!(!r.output.contains("画面与上次读取一致"), "{}", r.output);
    }

    #[tokio::test]
    async fn non_alt_identical_read_deduped() {
        let tool = make_tool_with_tab(&[b"stable output\n"]);
        let first = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(first.output.contains("stable output"), "{}", first.output);
        let second = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(
            second.output.contains("输出与上次读取一致"),
            "dedup marker expected: {}",
            second.output
        );
        assert!(
            !second.output.contains("stable output"),
            "{}",
            second.output
        );
        assert_eq!(
            second.metadata.unwrap()["unchanged"],
            serde_json::json!(true)
        );
    }

    #[tokio::test]
    async fn non_alt_tail_kb_escalation_breaks_dedup() {
        // 2026-09-22 发版 review 修复:模型读 tail_kb=1 拿到截断提示
        // 后用 tail_kb=32 重读,buffer 未变也必须拿到更早历史,不能
        // 被「输出与上次读取一致」挡回。
        let big = "y".repeat(100).as_str().to_string() + "\n";
        let chunk: String = big.repeat(20); // ≈ 2020 字节 > 1KB
        let tool = make_tool_with_tab(&[chunk.as_bytes()]);
        let first = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1", "tail_kb": 1}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(
            first.output.contains("更早的滚动历史已省略"),
            "{}",
            first.output
        );
        let escalated = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1", "tail_kb": 32}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(
            !escalated.output.contains("输出与上次读取一致"),
            "window escalation must be served, not deduped: {}",
            escalated.output
        );
        assert!(
            !escalated.output.contains("更早的滚动历史已省略"),
            "32 KB covers the whole buffer: {}",
            escalated.output
        );
        assert!(escalated.output.contains("yyy"), "{}", escalated.output);
        // 同窗口重读仍去重。
        let third = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1", "tail_kb": 32}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(
            third.output.contains("输出与上次读取一致"),
            "{}",
            third.output
        );
    }

    #[tokio::test]
    async fn description_mentions_read_only_and_scrub() {
        let tool = make_tool_with_tab(&[]);
        let d = tool.description(Locale::ZhCn).into_owned();
        assert!(d.contains("只读"));
        assert!(d.contains("脱敏") || d.contains("scrub") || d.contains("REDACTED"));
    }

    // ─── 本地化(2026-10-06):en 变体锁定;zh 断言见上方既有用例 ───

    #[tokio::test]
    async fn description_en_is_faithful_translation() {
        let tool = make_tool_with_tab(&[]);
        let d = tool.description(Locale::En);
        assert!(d.contains("read-only"), "{d}");
        assert!(d.contains("terminal_write"), "{d}");
        assert!(d.contains("REDACTED"), "{d}");
        assert!(d.contains("NOT \"tab idle\""), "{d}");
        assert!(!d.contains("只读"), "en 不得混入中文: {d}");
        // schema 参数描述同样双语。
        let en_schema = tool.parameters_schema(Locale::En);
        assert_eq!(
            en_schema["properties"]["tab_id"]["description"],
            "tab id to read; omit to get the tab list"
        );
        let zh_schema = tool.parameters_schema(Locale::ZhCn);
        assert_eq!(
            zh_schema["properties"]["tab_id"]["description"],
            "要读取的 tab id;缺省返回 tab 清单"
        );
    }

    #[tokio::test]
    async fn en_alt_screen_snapshot_header_is_english() {
        let tool = make_tool_with_tab(&[
            b"\x1b[?1049h".as_slice(),
            b"\x1b[1;1Hagent panel ready".as_slice(),
        ]);
        let r = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(
            r.output.contains("running a full-screen TUI"),
            "{}",
            r.output
        );
        assert!(r.output.contains("live screen snapshot"), "{}", r.output);
        assert!(r.output.contains("agent panel ready"), "{}", r.output);
        // 二次读取:en 去重提示行。
        let second = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(
            second.output.contains("screen unchanged since last read"),
            "{}",
            second.output
        );
    }

    #[tokio::test]
    async fn en_alt_truncation_note_is_english() {
        let screen_full = "x".repeat(80).as_str().to_string() + "\r\n";
        let chunk: String = screen_full.repeat(24);
        let tool = make_tool_with_tab(&[b"\x1b[?1049h".as_slice(), chunk.as_bytes()]);
        let r = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1", "tail_kb": 1}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(r.output.contains("top content omitted"), "{}", r.output);
        assert!(
            r.output.contains("re-read with a larger tail_kb"),
            "{}",
            r.output
        );
    }

    #[tokio::test]
    async fn en_non_alt_dedup_and_truncation_are_english() {
        // 去重提示。
        let tool = make_tool_with_tab(&[b"stable output\n"]);
        tool.execute(
            serde_json::json!({"tab_id": "tab-1"}),
            dummy_abort_rx(),
            Locale::En,
        )
        .await
        .unwrap();
        let second = tool
            .execute(
                serde_json::json!({"tab_id": "tab-1"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(
            second.output.contains("output unchanged since last read"),
            "{}",
            second.output
        );
        // 截断提示(滚动历史路径)。
        let big = "y".repeat(100).as_str().to_string() + "\n";
        let chunk: String = big.repeat(20);
        let tool2 = make_tool_with_tab(&[chunk.as_bytes()]);
        let r = tool2
            .execute(
                serde_json::json!({"tab_id": "tab-1", "tail_kb": 1}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(
            r.output.contains("earlier scrollback omitted"),
            "{}",
            r.output
        );
    }

    struct StubTerminalReadBridge {
        self_id: String,
        entries: Vec<crate::remote::peer_agent_access::RemoteAgentEntry>,
        screen_result: Result<
            crate::remote::peer_agent_access::RemoteReadOutput,
            crate::remote::peer_protocol::PeerErrorCode,
        >,
        observed_strict: std::sync::Mutex<Option<bool>>,
        observed_tail_kb: std::sync::Mutex<Option<Option<u64>>>,
    }

    #[async_trait::async_trait]
    impl crate::remote::peer_agent_access::RemoteAgentBridge for StubTerminalReadBridge {
        fn self_device_id(&self) -> Option<String> {
            Some(self.self_id.clone())
        }
        fn list_agents(
            &self,
            device_id: Option<&str>,
        ) -> Vec<crate::remote::peer_agent_access::RemoteAgentEntry> {
            self.entries
                .iter()
                .filter(|e| device_id.is_none_or(|d| e.device_id == d))
                .cloned()
                .collect()
        }
        fn resolve_remote(
            &self,
            pane_id: &str,
            device_id: Option<&str>,
        ) -> crate::remote::peer_agent_access::TargetResolution {
            let matched: Vec<_> = self
                .entries
                .iter()
                .filter(|e| e.pane_id == pane_id && device_id.is_none_or(|d| e.device_id == d))
                .cloned()
                .collect();
            match matched.len() {
                0 => crate::remote::peer_agent_access::TargetResolution::NotFound,
                1 => crate::remote::peer_agent_access::TargetResolution::Remote(Box::new(
                    matched.into_iter().next().unwrap(),
                )),
                _ => crate::remote::peer_agent_access::TargetResolution::Ambiguous {
                    candidates: matched
                        .into_iter()
                        .map(|e| (e.device_id, e.device_name))
                        .collect(),
                },
            }
        }
        async fn read_screen(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            tail_kb: Option<u64>,
            strict_scrub: bool,
        ) -> Result<
            crate::remote::peer_agent_access::RemoteReadOutput,
            crate::remote::peer_protocol::PeerErrorCode,
        > {
            *self.observed_strict.lock().unwrap() = Some(strict_scrub);
            *self.observed_tail_kb.lock().unwrap() = Some(tail_kb);
            self.screen_result.clone()
        }
        async fn read_report(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            _tail_kb: Option<u64>,
            _strict_scrub: bool,
        ) -> Result<
            crate::remote::peer_agent_access::RemoteReadOutput,
            crate::remote::peer_protocol::PeerErrorCode,
        > {
            Err(crate::remote::peer_protocol::PeerErrorCode::BadRequest)
        }
        async fn write_input(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            _input: crate::remote::peer_agent_access::RemoteWriteInput,
        ) -> Result<
            crate::remote::peer_agent_access::RemoteWriteOutcome,
            crate::remote::peer_protocol::PeerErrorCode,
        > {
            Err(crate::remote::peer_protocol::PeerErrorCode::BadRequest)
        }
        async fn answer_menu(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            _key: String,
            _waiting_token: String,
        ) -> Result<(), crate::remote::peer_protocol::PeerErrorCode> {
            Err(crate::remote::peer_protocol::PeerErrorCode::BadRequest)
        }
        async fn send_grant_decision(
            &self,
            _device_id: &str,
            _grant_id: &str,
            _pane_id: &str,
            _agent_id: &str,
            _generation: &str,
            _approved: bool,
        ) -> Result<(), String> {
            Err("unsupported".into())
        }
    }

    fn remote_entry(
        device_id: &str,
        device_name: &str,
        pane_id: &str,
        agent_id: &str,
        access_mode: crate::remote::peer_protocol::PeerAccessMode,
    ) -> crate::remote::peer_agent_access::RemoteAgentEntry {
        crate::remote::peer_agent_access::RemoteAgentEntry {
            device_id: device_id.into(),
            device_name: device_name.into(),
            pane_id: pane_id.into(),
            agent_id: agent_id.into(),
            generation: "gen-1".into(),
            state: crate::agents::state_registry::AgentRunState::Busy,
            access_mode,
            excerpt: "working".into(),
            cwd: Some("/srv/proj".into()),
            project: None,
            repo_key: None,
            git_branch: None,
            instance_number: Some(1),
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
            updated_at_ms: 0,
        }
    }

    #[tokio::test]
    async fn remote_list_read_scrub_and_ambiguous_disambiguation() {
        use crate::remote::peer_protocol::PeerAccessMode;
        let dev_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let dev_c = "01ARZ3NDEKTSV4RRFFQ69G5FAC";
        let api_secret = "sk-ant-api03-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let email = "alice@example.com";

        // 正向基线：Minimal 脱敏 Tier-0 key 但放过 email；Strict 两者都脱敏
        let base_key = crate::llm::scrub::scrub_text(api_secret, ScrubLevel::Minimal);
        assert!(base_key.text.contains("[REDACTED:anthropic-key]"));
        let base_email_min = crate::llm::scrub::scrub_text(email, ScrubLevel::Minimal);
        assert!(!base_email_min.had_redactions);
        let base_email_strict = crate::llm::scrub::scrub_text(email, ScrubLevel::Strict);
        assert!(base_email_strict.text.contains("[REDACTED:email]"));

        let mut tool = make_tool(new_terminal_history_store(), "conv-remote");
        *tool.scrub_level.lock().await = ScrubLevel::Minimal;
        tool.strict_scrub = false;
        let bridge = Arc::new(StubTerminalReadBridge {
            self_id: dev_a.into(),
            entries: vec![
                remote_entry(
                    dev_b,
                    &format!("Node B {api_secret}"),
                    "tab-shared",
                    "claude-code",
                    PeerAccessMode::Observe,
                ),
                remote_entry(
                    dev_c,
                    &format!("Node C {email}"),
                    "tab-shared",
                    "codex",
                    PeerAccessMode::Control,
                ),
                remote_entry(
                    dev_c,
                    "Node C",
                    "tab-agy",
                    crate::agents::catalog::ANTIGRAVITY_CLI_ID,
                    PeerAccessMode::Control,
                ),
            ],
            screen_result: Ok(crate::remote::peer_agent_access::RemoteReadOutput {
                text: format!("output {api_secret}\ncontact {email}\n"),
                truncated: true,
            }),
            observed_strict: std::sync::Mutex::new(None),
            observed_tail_kb: std::sync::Mutex::new(None),
        });
        tool.remote_bridge = Some(bridge.clone());

        // 对照组（Minimal + strict_scrub=false）：Tier-0 key 已脱敏，而 Strict-only email 仍存在
        let non_strict_read = tool
            .execute(
                json!({"tab_id": "tab-shared", "device_id": dev_c, "tail_kb": 4}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(!non_strict_read.output.contains(api_secret));
        assert!(non_strict_read.output.contains(email));

        // 启用 strict_scrub=true（覆盖 local Minimal）
        tool.strict_scrub = true;

        // 无参清单包含远程协作区且排除 AGY，并按 Strict 脱敏设备名
        let listed = tool
            .execute(json!({}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap();
        assert!(
            listed.output.contains("remote collaborative agents:"),
            "{}",
            listed.output
        );
        assert!(listed.output.contains("Node B") && listed.output.contains("tab-shared"));
        assert!(!listed.output.contains(api_secret) && !listed.output.contains("sk-ant-api03"));
        assert!(!listed.output.contains(email), "{}", listed.output);
        assert!(!listed.output.contains("tab-agy"));

        // 跨机同名 tab 未传 device_id 返回 Ambiguous 消歧错误，且远端设备名必须按 Strict 脱敏、ULID 保留
        let err = tool
            .execute(
                json!({"tab_id": "tab-shared"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap_err();
        match err {
            ToolError::InvalidArgs(ref msg) => {
                assert!(msg.contains("Node B") && msg.contains("Node C"), "{msg}");
                assert!(
                    !msg.contains(api_secret) && !msg.contains("sk-ant-api03"),
                    "{msg}"
                );
                assert!(!msg.contains(email), "{msg}");
                assert!(msg.contains("[REDACTED:anthropic-key]"), "{msg}");
                assert!(msg.contains("[REDACTED:email]"), "{msg}");
                assert!(msg.contains(dev_b) && msg.contains(dev_c), "{msg}");
            }
            other => panic!("expected InvalidArgs, got {other:?}"),
        }

        // 带 device_id 精确路由并在 A 端二次严格脱敏
        let read = tool
            .execute(
                json!({"tab_id": "tab-shared", "device_id": dev_c, "tail_kb": 4}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert_eq!(*bridge.observed_strict.lock().unwrap(), Some(true));
        assert_eq!(*bridge.observed_tail_kb.lock().unwrap(), Some(Some(4)));
        assert!(
            !read.output.contains(api_secret) && !read.output.contains("sk-ant-api03"),
            "A 端必须二次脱敏 API key: {}",
            read.output
        );
        assert!(
            !read.output.contains(email),
            "A 端 strict_scrub 必须二次脱敏 Strict-only email: {}",
            read.output
        );
        assert!(
            read.output.contains("[REDACTED:anthropic-key]"),
            "{}",
            read.output
        );
        assert!(read.output.contains("[REDACTED:email]"), "{}", read.output);
        assert_eq!(
            read.metadata.as_ref().unwrap()["hadRedactions"],
            json!(true)
        );
        assert!(read.output.contains("earlier scrollback omitted"));
    }

    #[tokio::test]
    async fn remote_screen_read_enforces_tail_kb_cap_and_utf8_boundary() {
        use crate::remote::peer_protocol::PeerAccessMode;
        let dev_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

        let mut payload = String::new();
        for i in 0..80 {
            payload.push_str(&format!(
                "line-{i:02} 中文日志片段 🦀 data-padding-1234567890\n"
            ));
        }
        assert!(payload.len() > 2500);

        let mut tool = make_tool(new_terminal_history_store(), "conv-tail");
        tool.strict_scrub = true;
        let bridge = Arc::new(StubTerminalReadBridge {
            self_id: dev_a.into(),
            entries: vec![remote_entry(
                dev_b,
                "Node B",
                "tab-r1",
                "claude-code",
                PeerAccessMode::Control,
            )],
            screen_result: Ok(crate::remote::peer_agent_access::RemoteReadOutput {
                text: payload.clone(),
                truncated: false, // 故意模拟对端忽略 tail_kb 返回超长正文且未标 truncated
            }),
            observed_strict: std::sync::Mutex::new(None),
            observed_tail_kb: std::sync::Mutex::new(None),
        });
        tool.remote_bridge = Some(bridge.clone());

        let read = tool
            .execute(
                json!({"tab_id": "tab-r1", "device_id": dev_b, "tail_kb": 1}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert_eq!(*bridge.observed_tail_kb.lock().unwrap(), Some(Some(1)));
        let meta = read.metadata.expect("metadata");
        assert_eq!(meta["truncated"], json!(true));
        let (header, body) = read
            .output
            .split_once(":\n")
            .expect("must include truncation header");
        assert!(
            header.contains("remote output exceeds 1 KB, earlier scrollback omitted(re-read with a larger tail_kb)"),
            "{header}"
        );
        assert!(body.len() <= 1024, "body len {} exceeds 1024", body.len());
        assert!(!body.is_empty());
        assert!(body.contains("line-79"), "must keep tail lines: {body}");
        assert!(!body.contains("line-00"), "head must be truncated: {body}");

        // 大于 PEER_SCREEN_MAX_BYTES/1024(8KB) 的 tail_kb 会夹紧到 8，并在截断时提示已到上限
        let read_capped = tool
            .execute(
                json!({"tab_id": "tab-r1", "device_id": dev_b, "tail_kb": 32}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert_eq!(*bridge.observed_tail_kb.lock().unwrap(), Some(Some(8)));
        assert!(!read_capped.output.contains("earlier scrollback omitted"));
    }

    #[tokio::test]
    async fn remote_list_cwd_scrubs_obfuscated_and_multiline_env_secrets() {
        use crate::remote::peer_protocol::PeerAccessMode;
        let dev_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let gh_plain = "ghp_1234567890abcdef1234567890abcdef1234";
        let gh_obf = "ghp_\u{200B}1234567890abcdef1234567890abcdef1234";
        let email_obf = "alice\u{200B}@example.com";
        let env_pw = "env_secret_val_99";

        let mut entry = remote_entry(
            dev_b,
            "Node B",
            "tab-obf",
            "claude-code",
            PeerAccessMode::Control,
        );
        entry.cwd = Some(format!("/srv/{gh_obf}/{email_obf}\nMY_SECRET={env_pw}"));

        let mut tool = make_tool(new_terminal_history_store(), "conv-obf");
        *tool.scrub_level.lock().await = ScrubLevel::Minimal;
        tool.strict_scrub = true;
        tool.remote_bridge = Some(Arc::new(StubTerminalReadBridge {
            self_id: dev_a.into(),
            entries: vec![entry],
            screen_result: Err(crate::remote::peer_protocol::PeerErrorCode::BadRequest),
            observed_strict: std::sync::Mutex::new(None),
            observed_tail_kb: std::sync::Mutex::new(None),
        }));

        let listed = tool
            .execute(json!({}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap()
            .output;
        assert!(
            !listed.contains(gh_plain) && !listed.contains("ghp_"),
            "{listed}"
        );
        assert!(!listed.contains("alice@example.com"), "{listed}");
        assert!(!listed.contains(env_pw), "{listed}");
        assert!(listed.contains("[REDACTED:email]"), "{listed}");
        assert!(listed.contains("[REDACTED:env-var-secret]"), "{listed}");
    }

    #[tokio::test]
    async fn strict_scrub_forces_strict_on_local_reads_and_remote_defeats_zero_width() {
        use crate::remote::peer_protocol::PeerAccessMode;
        let store = new_terminal_history_store();
        let entry = Arc::new(std::sync::Mutex::new(
            crate::pty::TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true))),
        ));
        entry
            .lock()
            .unwrap()
            .feed(b"normal line\ncontact alice@example.com\n");
        store.lock().unwrap().insert("t-local".into(), entry);

        let mut tool = make_tool(store.clone(), "conv-local-strict");
        *tool.scrub_level.lock().await = ScrubLevel::Minimal;
        tool.strict_scrub = true;

        // 1. 本地普通 tail 读取：即使 scrub_level=Minimal，strict_scrub=true 也必须强制 Strict 脱敏 email
        let local = tool
            .execute(json!({"tab_id": "t-local"}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap();
        assert!(
            !local.output.contains("alice@example.com"),
            "{}",
            local.output
        );
        assert!(
            local.output.contains("[REDACTED:email]"),
            "{}",
            local.output
        );

        // 2. 本地 alt-screen 读取同样强制 Strict
        let alt_entry = Arc::new(std::sync::Mutex::new(
            crate::pty::TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true))),
        ));
        alt_entry
            .lock()
            .unwrap()
            .feed(b"\x1b[?1049howner bob@example.com");
        store.lock().unwrap().insert("t-alt".into(), alt_entry);
        let alt_res = tool
            .execute(json!({"tab_id": "t-alt"}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap();
        assert!(
            !alt_res.output.contains("bob@example.com"),
            "{}",
            alt_res.output
        );
        assert!(
            alt_res.output.contains("[REDACTED:email]"),
            "{}",
            alt_res.output
        );

        // 3. 远程读屏通过 scrub_remote_text 清除零宽拆分的 secret 与 email
        let dev_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        tool.remote_bridge = Some(Arc::new(StubTerminalReadBridge {
            self_id: dev_a.into(),
            entries: vec![remote_entry(
                dev_b,
                "Node B",
                "r-zw",
                "claude-code",
                PeerAccessMode::Observe,
            )],
            screen_result: Ok(crate::remote::peer_agent_access::RemoteReadOutput {
                text: "ghp_\u{200B}1234567890abcdef1234567890abcdef1234 alice\u{200B}@example.com"
                    .into(),
                truncated: false,
            }),
            observed_strict: std::sync::Mutex::new(None),
            observed_tail_kb: std::sync::Mutex::new(None),
        }));
        let remote = tool
            .execute(
                json!({"tab_id": "r-zw", "device_id": dev_b}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(!remote.output.contains("ghp_"), "{}", remote.output);
        assert!(
            !remote.output.contains("alice@example.com"),
            "{}",
            remote.output
        );
        assert!(
            remote.output.contains("[REDACTED:email]"),
            "{}",
            remote.output
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_list_sample_handles_dead_foreground_leader_on_macos() {
        use portable_pty::{native_pty_system, CommandBuilder, PtySize};
        use std::io::{Read, Write};
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let src = dir.path().join("codex.c");
        let codex_bin = dir.path().join("codex");
        std::fs::write(
            &src,
            "#include <unistd.h>\nint main(void) { write(2, \"READY\\n\", 6); return pause(); }\n",
        )
        .unwrap();
        assert!(Command::new("cc")
            .arg(&src)
            .arg("-o")
            .arg(&codex_bin)
            .status()
            .unwrap()
            .success());
        std::fs::set_permissions(&codex_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let pair = native_pty_system().openpty(PtySize::default()).unwrap();
        let mut command = CommandBuilder::new("/bin/zsh");
        command.arg("-f");
        command.env("HOME", home.path());
        command.env("TERM", "xterm-256color");
        command.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
        command.cwd(home.path());
        let mut child = {
            let _lock = crate::pty::SHELL_SPAWN_LOCK.lock();
            pair.slave.spawn_command(command).unwrap()
        };
        drop(pair.slave);
        let shell_pid = child.process_id().unwrap();
        let fd = crate::pty::writer_store::dup_master_fd_for_shell(&*pair.master, Some(shell_pid))
            .unwrap();
        let mut writer = pair.master.take_writer().unwrap();
        let mut reader = pair.master.try_clone_reader().unwrap();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });

        let line = format!("/usr/bin/true | {}\r", codex_bin.display());
        writer.write_all(line.as_bytes()).unwrap();
        writer.flush().unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let (raw_pgid, identity) = loop {
            let pgid = nix::unistd::tcgetpgrp(fd.as_fd())
                .map(|p| p.as_raw())
                .unwrap_or(-1);
            let leader_gone = pgid > 0
                && pgid != shell_pid as i32
                && unsafe { libc::kill(pgid, 0) } != 0
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
            if leader_gone {
                if let Some(id) = crate::agents::instance::foreground_instance_for_fd(&fd) {
                    if id.pid != pgid && id.started_at != 0 {
                        break (pgid, id);
                    }
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for dead foreground leader pipeline (pgid={pgid}, shell={shell_pid})"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        };

        let catalog = crate::agents::catalog::load_catalog_from(None);
        let rows = crate::agents::running::process_snapshot();
        let sampled = native_list_sample(&fd, &catalog, &rows);
        assert!(
            matches!(
                sampled,
                Some((
                    sampled_id,
                    sampled_pid,
                    (crate::agents::running::FgMatch::Agent(ref agent), _),
                )) if sampled_id == identity && sampled_pid == identity.pid && agent.agent_id == "codex"
            ),
            "native_list_sample must handle dead foreground leader on macOS: {sampled:?}"
        );

        unsafe {
            libc::kill(-raw_pgid, libc::SIGKILL);
        }
        drop(writer);
        let _ = child.kill();
        drop(fd);
        drop(pair.master);
        let _ = child.wait();
    }

    #[tokio::test]
    async fn allow_local_agy_false_blocks_explicit_tab_id_for_registry_and_fg_agy_including_unverified(
    ) {
        use crate::agents::catalog::ANTIGRAVITY_CLI_ID;
        use crate::agents::running::{
            proc_row_windows, terminal_list_probe, FgMatch, TerminalListProbe,
        };
        use crate::agents::state_registry::{
            apply_payload, new_agent_state_registry, seed, AgentRunState,
        };
        use crate::pty::TuiInteractionPayload;
        use std::time::SystemTime;

        let store = new_terminal_history_store();
        for (id, screen) in [
            ("tab-agy-live", b"\x1b[?1049hSECRET_AGY_LIVE".as_slice()),
            ("tab-agy-exited", b"\x1b[?1049hSECRET_AGY_EXITED".as_slice()),
            ("tab-fg-agy", b"\x1b[?1049hSECRET_AGY_FG".as_slice()),
            ("tab-plain", b"PLAIN_OK_OUTPUT\n".as_slice()),
        ] {
            let mut e = TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
            e.feed(screen);
            store
                .lock()
                .unwrap()
                .insert(id.into(), Arc::new(std::sync::Mutex::new(e)));
        }
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "tab-agy-live",
            ANTIGRAVITY_CLI_ID,
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        seed(
            &registry,
            "tab-agy-exited",
            ANTIGRAVITY_CLI_ID,
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        apply_payload(
            &mut registry.lock(),
            &TuiInteractionPayload {
                kind: "agent_exited",
                tab_id: "tab-agy-exited".into(),
                agent_id: ANTIGRAVITY_CLI_ID.into(),
                excerpt: String::new(),
                options: vec![],
                status: None,
            },
            SystemTime::now(),
        );

        let mut tool = make_tool(store, "conv-agy-block");
        tool.state_registry = Some(registry);
        tool.allow_local_agy = false;
        attach_writer(&tool, "tab-agy-live");
        attach_writer(&tool, "tab-agy-exited");
        attach_writer(&tool, "tab-fg-agy");
        attach_writer(&tool, "tab-plain");

        for blocked_tab in ["tab-agy-live", "tab-agy-exited"] {
            let err = tool
                .execute(
                    json!({ "tab_id": blocked_tab }),
                    dummy_abort_rx(),
                    Locale::En,
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, ToolError::TargetNotFound(_)),
                "{blocked_tab}: {err:?}"
            );
            assert!(!err.to_string().contains("SECRET_AGY"), "{err}");
        }

        // 前台探测命中 AGY（含未核验 / 非 TUI 形态）时，即使 registry 尚未写入也必须拒读。
        fn fake_agy_probe(
            _fd: &crate::pty::writer_store::FgDetectFd,
            _catalog: &crate::agents::catalog::Catalog,
            _rows: &[crate::agents::running::ProcRow],
        ) -> TabFgAgyProbe {
            TabFgAgyProbe::IsAgy
        }
        let fg_err = tool
            .execute_with_probe(
                json!({ "tab_id": "tab-fg-agy" }),
                dummy_abort_rx(),
                Locale::En,
                Vec::new,
                fake_agy_probe,
            )
            .await
            .unwrap_err();
        assert!(matches!(fg_err, ToolError::TargetNotFound(_)), "{fg_err:?}");
        assert!(!fg_err.to_string().contains("SECRET_AGY"), "{fg_err}");

        let plain = tool
            .execute(
                json!({ "tab_id": "tab-plain" }),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(plain.output.contains("PLAIN_OK_OUTPUT"), "{}", plain.output);

        // 存活真实 PTY 探测返回 Indeterminate（如进程链/快照短暂不可读）时必须 fail-closed 拒读；
        // 首采 NonAgy 次采 Indeterminate 同样必须拒读。
        fn fake_indeterminate_probe(
            _fd: &crate::pty::writer_store::FgDetectFd,
            _catalog: &crate::agents::catalog::Catalog,
            _rows: &[crate::agents::running::ProcRow],
        ) -> TabFgAgyProbe {
            TabFgAgyProbe::Indeterminate
        }
        let indeterminate_err = tool
            .execute_with_probe(
                json!({ "tab_id": "tab-fg-agy" }),
                dummy_abort_rx(),
                Locale::En,
                Vec::new,
                fake_indeterminate_probe,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(indeterminate_err, ToolError::TargetNotFound(_)),
            "{indeterminate_err:?}"
        );
        assert!(!indeterminate_err.to_string().contains("SECRET_AGY"));

        fn fake_flaky_second_indeterminate_probe(
            _fd: &crate::pty::writer_store::FgDetectFd,
            _catalog: &crate::agents::catalog::Catalog,
            _rows: &[crate::agents::running::ProcRow],
        ) -> TabFgAgyProbe {
            static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            if CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                TabFgAgyProbe::NonAgy
            } else {
                TabFgAgyProbe::Indeterminate
            }
        }
        let second_indeterminate_err = tool
            .execute_with_probe(
                json!({ "tab_id": "tab-fg-agy" }),
                dummy_abort_rx(),
                Locale::En,
                Vec::new,
                fake_flaky_second_indeterminate_probe,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(second_indeterminate_err, ToolError::TargetNotFound(_)),
            "{second_indeterminate_err:?}"
        );

        // 未核验与非 TUI AGY 在底层 probe 同样映射为 AntigravityExcluded。
        let custom_catalog = crate::agents::catalog::load_catalog_from(None);
        let make_win_row = |pid: i32, parent: i32, path: &str, args: &[&str]| {
            let mut row = proc_row_windows(
                pid,
                parent,
                path,
                &args.iter().map(|s| (*s).to_string()).collect::<Vec<_>>(),
            );
            if let Some(crate::agents::running::NativeProcessCommand::Windows {
                started_at, ..
            }) = &mut row.native_command
            {
                *started_at = pid as u64;
            }
            row
        };
        let unverified_rows = vec![
            make_win_row(10, 1, "pwsh.exe", &["pwsh.exe"]),
            make_win_row(20, 10, "agy.exe", &["agy.exe"]),
        ];
        assert_eq!(
            terminal_list_probe(true, 10, 10, &unverified_rows, &custom_catalog),
            TerminalListProbe::AntigravityExcluded
        );
        let plain_rows = vec![make_win_row(10, 1, "pwsh.exe", &["pwsh.exe"])];
        assert!(matches!(
            terminal_list_probe(true, 10, 10, &plain_rows, &custom_catalog),
            TerminalListProbe::Verified(FgMatch::NoAgent, _)
        ));
    }

    #[tokio::test]
    async fn allow_local_agy_false_routes_same_named_tab_to_remote_without_ambiguous() {
        use crate::agents::catalog::ANTIGRAVITY_CLI_ID;
        use crate::agents::state_registry::{new_agent_state_registry, seed, AgentRunState};
        use crate::remote::peer_protocol::PeerAccessMode;

        let dev_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let store = new_terminal_history_store();
        let mut agy_entry = TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
        agy_entry.feed(b"\x1b[?1049hLOCAL_AGY_SECRET");
        store.lock().unwrap().insert(
            "shared-tab".into(),
            Arc::new(std::sync::Mutex::new(agy_entry)),
        );

        let registry = new_agent_state_registry();
        seed(
            &registry,
            "shared-tab",
            ANTIGRAVITY_CLI_ID,
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );

        let bridge = Arc::new(StubTerminalReadBridge {
            self_id: dev_a.into(),
            entries: vec![remote_entry(
                dev_b,
                "Node B",
                "shared-tab",
                "claude-code",
                PeerAccessMode::Observe,
            )],
            screen_result: Ok(crate::remote::peer_agent_access::RemoteReadOutput {
                text: "REMOTE_COLLAB_SCREEN".into(),
                truncated: false,
            }),
            observed_strict: std::sync::Mutex::new(None),
            observed_tail_kb: std::sync::Mutex::new(None),
        });

        let mut tool = make_tool(store, "conv-collision");
        tool.state_registry = Some(registry);
        tool.remote_bridge = Some(bridge);

        // allow_local_agy = true 时，本机 AGY 与远端同名碰撞报 Ambiguous。
        let amb_err = tool
            .execute(
                json!({ "tab_id": "shared-tab" }),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap_err();
        assert!(matches!(amb_err, ToolError::InvalidArgs(_)), "{amb_err:?}");
        assert!(amb_err.to_string().contains("ambiguous"), "{amb_err}");

        // allow_local_agy = false 时，本机 AGY 被视为不存在，直接路由至同名远端协作 tab。
        tool.allow_local_agy = false;
        let remote_res = tool
            .execute(
                json!({ "tab_id": "shared-tab" }),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(
            remote_res.output.contains("REMOTE_COLLAB_SCREEN"),
            "{}",
            remote_res.output
        );
        assert!(
            !remote_res.output.contains("LOCAL_AGY_SECRET"),
            "{}",
            remote_res.output
        );
    }

    #[tokio::test]
    async fn allow_local_agy_false_indeterminate_pty_routes_to_remote_without_ambiguous() {
        use crate::agents::state_registry::new_agent_state_registry;
        use crate::remote::peer_protocol::PeerAccessMode;

        let dev_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let store = new_terminal_history_store();
        let mut local_entry = TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
        local_entry.feed(b"\x1b[?1049hLOCAL_INDETERMINATE_SECRET");
        store.lock().unwrap().insert(
            "shared-tab".into(),
            Arc::new(std::sync::Mutex::new(local_entry)),
        );
        let bridge = Arc::new(StubTerminalReadBridge {
            self_id: dev_a.into(),
            entries: vec![remote_entry(
                dev_b,
                "Node B",
                "shared-tab",
                "claude-code",
                PeerAccessMode::Observe,
            )],
            screen_result: Ok(crate::remote::peer_agent_access::RemoteReadOutput {
                text: "REMOTE_COLLAB_SCREEN".into(),
                truncated: false,
            }),
            observed_strict: std::sync::Mutex::new(None),
            observed_tail_kb: std::sync::Mutex::new(None),
        });

        let mut tool = make_tool(store, "conv-indeterminate-remote");
        tool.state_registry = Some(new_agent_state_registry());
        tool.remote_bridge = Some(bridge);
        tool.allow_local_agy = false;
        attach_writer(&tool, "shared-tab");

        fn fake_indeterminate_probe(
            _fd: &crate::pty::writer_store::FgDetectFd,
            _catalog: &crate::agents::catalog::Catalog,
            _rows: &[crate::agents::running::ProcRow],
        ) -> TabFgAgyProbe {
            TabFgAgyProbe::Indeterminate
        }
        let res = tool
            .execute_with_probe(
                json!({ "tab_id": "shared-tab" }),
                dummy_abort_rx(),
                Locale::En,
                Vec::new,
                fake_indeterminate_probe,
            )
            .await
            .unwrap();
        assert!(
            res.output.contains("REMOTE_COLLAB_SCREEN"),
            "{}",
            res.output
        );
        assert!(!res.output.contains("LOCAL_INDETERMINATE_SECRET"));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn allow_local_agy_false_blocks_explicit_tab_id_for_real_verified_and_unverified_agy_on_macos(
    ) {
        use portable_pty::{native_pty_system, CommandBuilder, PtySize};
        use std::io::{Read, Write};
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let agy_src = dir.path().join("agy.c");
        let agy_bin = dir.path().join("agy");
        std::fs::write(
            &agy_src,
            "#include <stdio.h>\n#include <string.h>\n#include <unistd.h>\nint main(int argc, char **argv) {\n  if (argc > 1 && strcmp(argv[1], \"--help\") == 0) {\n    printf(\"  --conversation   Resume by ID\\n  acp   Start ACP\\n\");\n    return 0;\n  }\n  return pause();\n}\n",
        )
        .unwrap();
        assert!(Command::new("cc")
            .arg(&agy_src)
            .arg("-o")
            .arg(&agy_bin)
            .status()
            .unwrap()
            .success());
        std::fs::set_permissions(&agy_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let fake_agy_src = dir.path().join("fake_agy.c");
        let fake_agy_dir = dir.path().join("unverified");
        std::fs::create_dir_all(&fake_agy_dir).unwrap();
        let fake_agy_bin = fake_agy_dir.join("agy");
        std::fs::write(
            &fake_agy_src,
            "#include <unistd.h>\nint main(void) { return pause(); }\n",
        )
        .unwrap();
        assert!(Command::new("cc")
            .arg(&fake_agy_src)
            .arg("-o")
            .arg(&fake_agy_bin)
            .status()
            .unwrap()
            .success());
        std::fs::set_permissions(&fake_agy_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let spawn_pty_with_bin = |bin: &std::path::Path, args: &str| {
            let pair = native_pty_system().openpty(PtySize::default()).unwrap();
            let mut command = CommandBuilder::new("/bin/zsh");
            command.arg("-f");
            command.env("HOME", home.path());
            command.env("TERM", "xterm-256color");
            command.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
            command.cwd(home.path());
            let child = {
                let _lock = crate::pty::SHELL_SPAWN_LOCK.lock();
                pair.slave.spawn_command(command).unwrap()
            };
            drop(pair.slave);
            let shell_pid = child.process_id().unwrap();
            let fd =
                crate::pty::writer_store::dup_master_fd_for_shell(&*pair.master, Some(shell_pid))
                    .unwrap();
            let mut writer = pair.master.take_writer().unwrap();
            let mut reader = pair.master.try_clone_reader().unwrap();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            });
            let cmd = format!("{} {}\r", bin.display(), args);
            writer.write_all(cmd.as_bytes()).unwrap();
            writer.flush().unwrap();

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let fg_pid = loop {
                if let Some(id) = crate::agents::instance::foreground_instance_for_fd(&fd) {
                    if id.pid != shell_pid as i32 && id.started_at != 0 {
                        break id.pid;
                    }
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for agy foreground process"
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            };
            (pair.master, child, fd, writer, fg_pid)
        };

        let mut catalog = crate::agents::catalog::load_catalog_from(None);
        catalog
            .agents
            .iter_mut()
            .find(|entry| entry.is_antigravity_cli())
            .unwrap()
            .detect
            .command = agy_bin.to_string_lossy().into_owned();

        // 1) 已核验交互式 AGY：桌面 allow_local_agy=true 可读，IM/SPA allow_local_agy=false 拒读。
        let (master1, mut child1, fd1, writer1, fg_pid1) =
            spawn_pty_with_bin(&agy_bin, "--conversation c1");
        let store = new_terminal_history_store();
        let mut e1 = TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
        e1.feed(b"\x1b[?1049hVERIFIED_AGY_SCREEN");
        let alive1 = e1.alive.clone();
        store
            .lock()
            .unwrap()
            .insert("tab-verified".into(), Arc::new(std::sync::Mutex::new(e1)));
        let mut tool = make_tool(store, "conv-macos-agy");
        tool.catalog = Arc::new(catalog);
        tool.writers.insert(
            "tab-verified".into(),
            crate::pty::writer_store::WriterEntry {
                writer: Arc::new(parking_lot::Mutex::new(writer1)),
                alive: alive1,
                fg_fd: fd1,
                domain: crate::pty::pane_writer::PaneWriteDomain::new(),
            },
        );
        let desktop_read = tool
            .execute(
                json!({ "tab_id": "tab-verified" }),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(
            desktop_read.output.contains("VERIFIED_AGY_SCREEN"),
            "{}",
            desktop_read.output
        );
        tool.allow_local_agy = false;
        let im_err = tool
            .execute(
                json!({ "tab_id": "tab-verified" }),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap_err();
        assert!(matches!(im_err, ToolError::TargetNotFound(_)), "{im_err:?}");
        unsafe {
            libc::kill(-fg_pid1, libc::SIGKILL);
        }
        tool.writers.remove("tab-verified");
        drop(master1);
        let _ = child1.kill();
        let _ = child1.wait();

        // 2) 未核验 AGY 形态：allow_local_agy=false 同样拒读。
        let (master2, mut child2, fd2, writer2, fg_pid2) = spawn_pty_with_bin(&fake_agy_bin, "");
        let mut e2 = TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
        e2.feed(b"\x1b[?1049hUNVERIFIED_AGY_SCREEN");
        let alive2 = e2.alive.clone();
        tool.store
            .lock()
            .unwrap()
            .insert("tab-unverified".into(), Arc::new(std::sync::Mutex::new(e2)));
        tool.writers.insert(
            "tab-unverified".into(),
            crate::pty::writer_store::WriterEntry {
                writer: Arc::new(parking_lot::Mutex::new(writer2)),
                alive: alive2,
                fg_fd: fd2,
                domain: crate::pty::pane_writer::PaneWriteDomain::new(),
            },
        );
        let unverified_err = tool
            .execute(
                json!({ "tab_id": "tab-unverified" }),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(unverified_err, ToolError::TargetNotFound(_)),
            "{unverified_err:?}"
        );
        unsafe {
            libc::kill(-fg_pid2, libc::SIGKILL);
        }
        tool.writers.remove("tab-unverified");
        drop(master2);
        let _ = child2.kill();
        let _ = child2.wait();
    }

    #[tokio::test]
    async fn terminal_read_tags_local_agy_metadata_and_omits_for_non_agy_or_indeterminate() {
        use crate::agents::catalog::ANTIGRAVITY_CLI_ID;
        use crate::agents::state_registry::{new_agent_state_registry, seed, AgentRunState};

        let store = new_terminal_history_store();
        let mut agy_alt = TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
        agy_alt.feed(b"\x1b[?1049hAGY_ALT_CONTENT");
        let mut plain_tab = TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
        plain_tab.feed(b"PLAIN_LINE\n");
        let mut empty_agy = TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
        empty_agy.feed(b"");
        let mut non_alt_agy = TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
        non_alt_agy.feed(b"AGY_TAIL_LINE\n");
        let mut sudo_tab = TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
        sudo_tab.feed(b"SUDO_OUTPUT\n");

        {
            let mut g = store.lock().unwrap();
            g.insert(
                "tab-agy-alt".into(),
                Arc::new(std::sync::Mutex::new(agy_alt)),
            );
            g.insert(
                "tab-plain".into(),
                Arc::new(std::sync::Mutex::new(plain_tab)),
            );
            g.insert(
                "tab-agy-empty".into(),
                Arc::new(std::sync::Mutex::new(empty_agy)),
            );
            g.insert(
                "tab-agy-tail".into(),
                Arc::new(std::sync::Mutex::new(non_alt_agy)),
            );
            g.insert("tab-sudo".into(), Arc::new(std::sync::Mutex::new(sudo_tab)));
        }

        let reg = new_agent_state_registry();
        for id in ["tab-agy-alt", "tab-agy-empty", "tab-agy-tail"] {
            seed(
                &reg,
                id,
                ANTIGRAVITY_CLI_ID,
                AgentRunState::Running,
                String::new(),
                vec![],
                None,
            );
        }

        let mut tool = make_tool(store, "conv-meta");
        tool.state_registry = Some(reg.clone());
        attach_writer(&tool, "tab-sudo");

        // alt 快照 + alt 未变均带 localAgy: true
        let alt1 = tool
            .execute(
                json!({ "tab_id": "tab-agy-alt" }),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert_eq!(
            alt1.metadata.as_ref().and_then(|m| m.get("localAgy")),
            Some(&json!(true))
        );
        let alt2 = tool
            .execute(
                json!({ "tab_id": "tab-agy-alt" }),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert_eq!(
            alt2.metadata.as_ref().and_then(|m| m.get("localAgy")),
            Some(&json!(true))
        );

        // 空缓冲带 localAgy: true
        let empty = tool
            .execute(
                json!({ "tab_id": "tab-agy-empty" }),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert_eq!(
            empty.metadata.as_ref().and_then(|m| m.get("localAgy")),
            Some(&json!(true))
        );

        // 非 alt 正常输出 + 非 alt 未变均带 localAgy: true
        let tail1 = tool
            .execute(
                json!({ "tab_id": "tab-agy-tail" }),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert_eq!(
            tail1.metadata.as_ref().and_then(|m| m.get("localAgy")),
            Some(&json!(true))
        );
        let tail2 = tool
            .execute(
                json!({ "tab_id": "tab-agy-tail" }),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert_eq!(
            tail2.metadata.as_ref().and_then(|m| m.get("localAgy")),
            Some(&json!(true))
        );

        // 非 AGY tab 不带 localAgy
        let plain = tool
            .execute(
                json!({ "tab_id": "tab-plain" }),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert_eq!(
            plain.metadata.as_ref().and_then(|m| m.get("localAgy")),
            None
        );

        // Indeterminate (如 sudo tab) 在 allow_local_agy = true 时不误标 localAgy
        fn indeterminate_probe(
            _fd: &crate::pty::writer_store::FgDetectFd,
            _catalog: &crate::agents::catalog::Catalog,
            _rows: &[crate::agents::running::ProcRow],
        ) -> TabFgAgyProbe {
            TabFgAgyProbe::Indeterminate
        }
        let sudo = tool
            .execute_with_probe(
                json!({ "tab_id": "tab-sudo" }),
                dummy_abort_rx(),
                Locale::En,
                Vec::new,
                indeterminate_probe,
            )
            .await
            .unwrap();
        assert_eq!(sudo.metadata.as_ref().and_then(|m| m.get("localAgy")), None);

        // is_local_tab_detected_as_agy_with 对 Indeterminate / NoPty / NonAgy 返回 false，仅 IsAgy 或 registry 返回 true
        assert!(!is_local_tab_detected_as_agy_with(
            "tab-sudo",
            &tool.writers,
            &tool.catalog,
            None,
            Vec::new,
            indeterminate_probe,
        ));
        fn agy_probe(
            _fd: &crate::pty::writer_store::FgDetectFd,
            _catalog: &crate::agents::catalog::Catalog,
            _rows: &[crate::agents::running::ProcRow],
        ) -> TabFgAgyProbe {
            TabFgAgyProbe::IsAgy
        }
        assert!(is_local_tab_detected_as_agy_with(
            "tab-sudo",
            &tool.writers,
            &tool.catalog,
            None,
            Vec::new,
            agy_probe,
        ));

        // 无参清单路径：render_terminal_list_with_flags 在含本机 AGY 且 allow_local_agy=true 时返回 (_, true)，
        // 非 AGY 或 allow_local_agy=false 时返回 (_, false)
        let agy_sample = |id: &str,
                          _: &crate::pty::writer_store::FgDetectFd,
                          _: &[crate::agents::running::ProcRow]| {
            let outcome = if id == "tab-sudo" {
                crate::agents::running::FgMatch::Agent(crate::agents::running::RunningAgent {
                    agent_id: ANTIGRAVITY_CLI_ID.into(),
                    pid: 9,
                })
            } else {
                crate::agents::running::FgMatch::NoAgent
            };
            let rows = if id == "tab-sudo" {
                vec![(9, 1, vec!["agy".into()], vec![], vec![], 1)]
            } else {
                vec![]
            };
            Some((
                crate::agents::instance::InstanceIdentity {
                    pid: 1,
                    started_at: 1,
                },
                1,
                (outcome, rows),
            ))
        };
        let (list_with_agy, flag_with_agy) = render_terminal_list_with_flags(
            tool.store.clone(),
            tool.writers.clone(),
            tool.catalog.clone(),
            tool.grants.clone(),
            None,
            true,
            None,
            Vec::new,
            agy_sample,
            |_| Some("/repo".into()),
        );
        assert!(list_with_agy.contains("tab-sudo") && flag_with_agy);
        let (list_without_agy, flag_without_agy) = render_terminal_list_with_flags(
            tool.store.clone(),
            tool.writers.clone(),
            tool.catalog.clone(),
            tool.grants.clone(),
            None,
            false,
            None,
            Vec::new,
            agy_sample,
            |_| Some("/repo".into()),
        );
        assert!(!list_without_agy.contains("tab-sudo") && !flag_without_agy);
    }

    #[tokio::test]
    async fn real_pty_missing_or_overflow_shell_pid_fails_closed_as_indeterminate() {
        use crate::pty::writer_store::FgDetectFd;
        use crate::remote::peer_protocol::PeerAccessMode;

        let catalog = crate::agents::catalog::load_catalog_from(None);

        // 1. 测试桩 FgDetectFd::for_test() 保持返回 NoPty / false
        let test_fd = FgDetectFd::for_test();
        assert_eq!(
            native_tab_fg_agy_probe(&test_fd, &catalog, &[]),
            TabFgAgyProbe::NoPty
        );

        // 2. 真实 PTY 缺失 shell_pid（及 u32::MAX 溢出）均返回 Indeterminate
        #[cfg(unix)]
        let real_fds = {
            let f1 = std::fs::File::open("/dev/null").unwrap();
            let f2 = std::fs::File::open("/dev/null").unwrap();
            let f3 = std::fs::File::open("/dev/null").unwrap();
            vec![
                FgDetectFd::from_owned(f1.into()),
                FgDetectFd::from_owned_with_shell_pid(f2.into(), None),
                FgDetectFd::from_owned_with_shell_pid(f3.into(), Some(u32::MAX)),
            ]
        };
        #[cfg(not(unix))]
        let real_fds = vec![
            FgDetectFd::from_shell_pid(None),
            FgDetectFd::from_shell_pid(Some(u32::MAX)),
        ];

        for (idx, real_fd) in real_fds.into_iter().enumerate() {
            assert_eq!(
                native_tab_fg_agy_probe(&real_fd, &catalog, &[]),
                TabFgAgyProbe::Indeterminate,
                "case {idx}: real PTY without valid i32 shell_pid must fail-closed as Indeterminate"
            );

            let dev_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
            let dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
            let store = new_terminal_history_store();
            let mut local_entry = TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
            local_entry.feed(b"\x1b[?1049hREAL_PTY_NO_PID_SECRET");
            let alive = local_entry.alive.clone();
            store.lock().unwrap().insert(
                "shared-tab".into(),
                Arc::new(std::sync::Mutex::new(local_entry)),
            );

            let mut tool = make_tool(store, "conv-real-nopid");
            tool.allow_local_agy = false;
            tool.writers.insert(
                "shared-tab".into(),
                crate::pty::writer_store::WriterEntry {
                    writer: Arc::new(parking_lot::Mutex::new(Box::new(std::io::sink()))),
                    alive,
                    fg_fd: real_fd,
                    domain: crate::pty::pane_writer::PaneWriteDomain::new(),
                },
            );

            assert!(is_local_tab_agy_excluded_with(
                "shared-tab",
                &tool.writers,
                &tool.catalog,
                None,
                Vec::new,
                native_tab_fg_agy_probe,
            ));

            let err = tool
                .execute(
                    json!({ "tab_id": "shared-tab" }),
                    dummy_abort_rx(),
                    Locale::En,
                )
                .await
                .unwrap_err();
            assert!(matches!(err, ToolError::TargetNotFound(_)), "{err:?}");

            // 挂接同名远端协作 tab 时，本机真实 PTY 缺 shell_pid 排除且不触发 Ambiguous 碰撞
            tool.remote_bridge = Some(Arc::new(StubTerminalReadBridge {
                self_id: dev_a.into(),
                entries: vec![remote_entry(
                    dev_b,
                    "Node B",
                    "shared-tab",
                    "claude-code",
                    PeerAccessMode::Observe,
                )],
                screen_result: Ok(crate::remote::peer_agent_access::RemoteReadOutput {
                    text: "REMOTE_COLLAB_SCREEN".into(),
                    truncated: false,
                }),
                observed_strict: std::sync::Mutex::new(None),
                observed_tail_kb: std::sync::Mutex::new(None),
            }));
            let remote_res = tool
                .execute(
                    json!({ "tab_id": "shared-tab" }),
                    dummy_abort_rx(),
                    Locale::En,
                )
                .await
                .unwrap();
            assert!(remote_res.output.contains("REMOTE_COLLAB_SCREEN"));
            assert!(!remote_res.output.contains("REAL_PTY_NO_PID_SECRET"));
        }

        // FgDetectFd::for_test() 保持返回 false，不误排除
        let store = new_terminal_history_store();
        let entry = TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
        store
            .lock()
            .unwrap()
            .insert("tab-dummy".into(), Arc::new(std::sync::Mutex::new(entry)));
        let tool_dummy = make_tool(store, "conv-dummy");
        attach_writer(&tool_dummy, "tab-dummy");
        assert!(!is_local_tab_agy_excluded_with(
            "tab-dummy",
            &tool_dummy.writers,
            &tool_dummy.catalog,
            None,
            Vec::new,
            native_tab_fg_agy_probe,
        ));
    }
}
