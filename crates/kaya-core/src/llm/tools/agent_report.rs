//! crates/kaya-core/src/llm/tools/agent_report.rs
//! agent_report — 按需深读某 tab 滚动日志尾部(L2,2026-09-24,
//! 分层上下文 v2,spec §3.6)。窗口比 terminal_read 大(默认 64KB,
//! 上限 256KB),回答「这个 agent 这段时间做了什么/在改哪些文件」。
//!
//! 隐私不变量:先 clean_terminal_text 还原行覆写、后 scrub_text
//! (E54:顺序反了,zsh 折行重绘切碎的 secret 会绕过 scrub)。
//! kaya-cli 不注册(无 PTY 环境)。

use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::llm::locale::Locale;
use crate::llm::scrub::{scrub_text, ScrubLevel};
use crate::llm::tool_registry::{Tool, ToolError, ToolResult};

pub const DEFAULT_REPORT_TAIL_KB: u64 = 64;
pub const MAX_REPORT_TAIL_KB: u64 = 256;

pub struct AgentReportTool {
    /// 与 TerminalReadTool 共享同一 Arc(llm_commands.rs / inbound.rs 注入)。
    pub scrub_level: Arc<tokio::sync::Mutex<ScrubLevel>>,
    pub allowed_tabs: Option<std::collections::HashSet<String>>,
    pub remote_bridge: Option<Arc<dyn crate::remote::peer_agent_access::RemoteAgentBridge>>,
    pub strict_scrub: bool,
    pub allow_local_agy: bool,
    pub writers: crate::pty::writer_store::TerminalWriterStore,
    pub catalog: Arc<crate::agents::catalog::Catalog>,
    pub state_registry: Option<crate::agents::state_registry::AgentStateRegistry>,
}

#[derive(Deserialize)]
struct Args {
    tab_id: String,
    tail_kb: Option<u64>,
    device_id: Option<String>,
}

impl AgentReportTool {
    /// 可注入 home 的执行路径(测试用 tempdir;生产 execute 传
    /// get_home_dir)。spawn_blocking 读文件,不占 async executor。
    /// `locale` 决定 [host] 提示与错误文案的语言(2026-10-06 本地化)。
    pub async fn execute_with_home(
        &self,
        args: Value,
        abort_rx: tokio::sync::watch::Receiver<bool>,
        home: &std::path::Path,
        locale: Locale,
    ) -> Result<ToolResult, ToolError> {
        self.execute_with_home_inner(
            args,
            abort_rx,
            home,
            locale,
            crate::agents::running::process_snapshot,
            super::terminal_read::native_tab_fg_agy_probe,
        )
        .await
    }

    #[cfg(test)]
    async fn execute_with_home_and_probe(
        &self,
        args: Value,
        abort_rx: tokio::sync::watch::Receiver<bool>,
        home: &std::path::Path,
        locale: Locale,
        snapshot: fn() -> Vec<crate::agents::running::ProcRow>,
        probe: fn(
            &crate::pty::writer_store::FgDetectFd,
            &crate::agents::catalog::Catalog,
            &[crate::agents::running::ProcRow],
        ) -> super::terminal_read::TabFgAgyProbe,
    ) -> Result<ToolResult, ToolError> {
        self.execute_with_home_inner(args, abort_rx, home, locale, snapshot, probe)
            .await
    }

    async fn execute_with_home_inner(
        &self,
        args: Value,
        _abort_rx: tokio::sync::watch::Receiver<bool>,
        home: &std::path::Path,
        locale: Locale,
        snapshot: fn() -> Vec<crate::agents::running::ProcRow>,
        probe: fn(
            &crate::pty::writer_store::FgDetectFd,
            &crate::agents::catalog::Catalog,
            &[crate::agents::running::ProcRow],
        ) -> super::terminal_read::TabFgAgyProbe,
    ) -> Result<ToolResult, ToolError> {
        let args: Args =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
        let zh = locale.is_zh();
        // 显式 tab_id 预检(2026-09-24,评审 I-1):不靠下游错误文案
        // 匹配分类 —— 非法 id 在这里直接 InvalidArgs,read 侧任何失败
        // 一律 TargetNotFound + terminal_read 提示(2026-09-29 起从
        // NotFound 分出:工具在、目标没了,IM/喂回文案据此区分)。
        if !crate::history::io::is_valid_tab_id(&args.tab_id) {
            return Err(ToolError::InvalidArgs(format!(
                "invalid tab_id {:?} (must match ^[A-Za-z0-9_-]{{1,64}}$)",
                args.tab_id
            )));
        }
        let device_id = super::validate_optional_device_id(args.device_id.as_deref())?;
        if let Some(allowed) = &self.allowed_tabs {
            if !allowed.contains(&args.tab_id) {
                return Err(ToolError::TargetNotFound(format!(
                    "unknown tab_id {:?}; tab is out of scope for this request",
                    args.tab_id
                )));
            }
        }
        let local_agy_excluded = if !self.allow_local_agy {
            super::terminal_read::is_local_tab_agy_excluded_with_runner(
                &args.tab_id,
                &self.writers,
                &self.catalog,
                self.state_registry.as_ref(),
                snapshot,
                probe,
            )
            .await?
        } else {
            false
        };
        let local_file_exists = crate::pty::scrollback::scrollback_log_path_for(home, &args.tab_id)
            .is_ok_and(|path| path.is_file());
        let has_local = local_file_exists && !local_agy_excluded;
        // 严格单次目标解析（#14）：禁止在错误分支二次调用 resolve_agent_target，
        // 防止并发切回 Remote 后错误地忽略远端结果并落入读取本机同名日志。
        let resolution = crate::remote::peer_agent_access::resolve_agent_target(
            &args.tab_id,
            device_id.as_deref(),
            has_local,
            super::effective_remote_bridge(self.remote_bridge.as_deref()),
        );
        match resolution {
            crate::remote::peer_agent_access::TargetResolution::Remote(entry) => {
                let local_level = *self.scrub_level.lock().await;
                let entry = match super::map_target_resolution(
                    &args.tab_id,
                    crate::remote::peer_agent_access::TargetResolution::Remote(entry),
                    zh,
                    self.strict_scrub,
                    local_level,
                )? {
                    super::ResolvedToolTarget::Remote(entry) => entry,
                    super::ResolvedToolTarget::Local => {
                        return Err(ToolError::Execution("unexpected_local_resolution".into()));
                    }
                };
                let bridge = super::effective_remote_bridge(self.remote_bridge.as_deref())
                    .ok_or_else(|| ToolError::Execution("remote_bridge_unavailable".into()))?;
                let remote_max_tail_kb =
                    (crate::remote::peer_protocol::PEER_REPORT_MAX_BYTES as u64 / 1024).max(1);
                let default_tail_kb = crate::remote::peer_protocol::PEER_REPORT_DEFAULT_KB
                    .clamp(1, remote_max_tail_kb);
                let remote_tail_kb = args.tail_kb.map(|k| k.clamp(1, remote_max_tail_kb));
                let tail_kb_label = remote_tail_kb.unwrap_or(default_tail_kb);
                let remote = bridge
                    .read_report(&entry, remote_tail_kb, self.strict_scrub)
                    .await
                    .map_err(|code| {
                        super::map_peer_error(
                            code,
                            &format!("{}:{}", entry.device_id, entry.pane_id),
                            zh,
                        )
                    })?;
                let remote_trimmed = remote.text.trim();
                if remote_trimmed.is_empty()
                    || remote_trimmed == crate::remote::peer_protocol::PEER_REPORT_EMPTY_HINT
                {
                    return Ok(ToolResult {
                        output: if zh {
                            "[host] 该远程 Agent 实例自基线以来暂无新的滚动日志输出；请改用 terminal_read 查看当前实时画面。"
                                .to_string()
                        } else {
                            "[host] No new scrollback output for this remote agent instance since baseline yet; use terminal_read to inspect the live screen."
                                .to_string()
                        },
                        metadata: Some(json!({
                            "remote": true,
                            "deviceId": entry.device_id,
                            "hadRedactions": false,
                            "redactions": [],
                            "truncated": false,
                        })),
                    });
                }
                let scrub_result =
                    super::scrub_remote_text(&remote.text, self.strict_scrub, local_level);
                if scrub_result.text.trim().is_empty() {
                    return Ok(ToolResult {
                        output: if zh {
                            "[host] 远程滚动日志为空或内容均被脱敏；请改用 terminal_read 查看当前实时画面。"
                                .to_string()
                        } else {
                            "[host] The remote scrollback log is empty or all content was redacted; use terminal_read to inspect the live screen."
                                .to_string()
                        },
                        metadata: Some(json!({
                            "remote": true,
                            "deviceId": entry.device_id,
                            "hadRedactions": scrub_result.had_redactions,
                            "redactions": scrub_result.redactions,
                            "truncated": remote.truncated,
                        })),
                    });
                }
                let hint = if tail_kb_label < remote_max_tail_kb {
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
                let output = if remote.truncated {
                    if zh {
                        format!(
                            "[host] 以下为远程 tab 滚动日志尾部 {tail_kb_label} KB,更早内容已省略{hint}:\n{}",
                            scrub_result.text
                        )
                    } else {
                        format!(
                            "[host] tail of remote tab's scrollback log ({tail_kb_label} KB) below; earlier content omitted{hint}:\n{}",
                            scrub_result.text
                        )
                    }
                } else {
                    scrub_result.text
                };
                return Ok(ToolResult {
                    output,
                    metadata: Some(json!({
                        "remote": true,
                        "deviceId": entry.device_id,
                        "hadRedactions": scrub_result.had_redactions,
                        "redactions": scrub_result.redactions,
                        "truncated": remote.truncated,
                    })),
                });
            }
            other @ (crate::remote::peer_agent_access::TargetResolution::Ambiguous { .. }
            | crate::remote::peer_agent_access::TargetResolution::DeviceOffline {
                ..
            }
            | crate::remote::peer_agent_access::TargetResolution::StaleInstance) => {
                let local_level = *self.scrub_level.lock().await;
                return Err(super::map_target_resolution(
                    &args.tab_id,
                    other,
                    zh,
                    self.strict_scrub,
                    local_level,
                )
                .expect_err("non-target resolution must map to Err"));
            }
            crate::remote::peer_agent_access::TargetResolution::NotFound => {
                let self_id = super::effective_remote_bridge(self.remote_bridge.as_deref())
                    .and_then(|bridge| bridge.self_device_id())
                    .filter(|id| !id.is_empty());
                if local_agy_excluded
                    || device_id
                        .as_deref()
                        .is_some_and(|dev_id| self_id.as_deref() != Some(dev_id))
                {
                    let local_level = *self.scrub_level.lock().await;
                    return Err(super::map_target_resolution(
                        &args.tab_id,
                        crate::remote::peer_agent_access::TargetResolution::NotFound,
                        zh,
                        self.strict_scrub,
                        local_level,
                    )
                    .expect_err("NotFound resolution must map to Err"));
                }
            }
            crate::remote::peer_agent_access::TargetResolution::Local { pane_id: _ } => {}
        }
        let tail_kb = args
            .tail_kb
            .unwrap_or(DEFAULT_REPORT_TAIL_KB)
            .clamp(1, MAX_REPORT_TAIL_KB);
        let max_bytes = usize::try_from(tail_kb * 1024).unwrap_or(usize::MAX);
        let home = home.to_path_buf();
        let tab_id = args.tab_id.clone();
        let (raw, truncated) = tokio::task::spawn_blocking(move || {
            crate::pty::scrollback::read_scrollback_tail_for(&home, &tab_id, max_bytes)
        })
        .await
        .map_err(|e| ToolError::Execution(e.to_string()))?
        .map_err(|e| {
            ToolError::TargetNotFound(if zh {
                format!("{e};该 tab 暂无滚动日志,当前画面请改用 terminal_read")
            } else {
                format!("{e}; no scrollback log for this tab yet; use terminal_read for the current screen")
            })
        })?;
        let touched_local_agy = if self.allow_local_agy {
            super::terminal_read::is_local_tab_detected_as_agy_with_runner(
                &args.tab_id,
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
        // ── 隐私闸:先还原行覆写,后 scrub(顺序锁死)──
        let cleaned = crate::pty::history::clean_terminal_text(&raw);
        let level = if self.strict_scrub {
            ScrubLevel::Strict
        } else {
            *self.scrub_level.lock().await
        };
        let scrub_result = scrub_text(&cleaned, level);
        if scrub_result.text.trim().is_empty() {
            return Ok(super::terminal_read::with_local_agy_metadata(
                ToolResult {
                    output: if zh {
                        "[host] 滚动日志为空或内容均被脱敏。".to_string()
                    } else {
                        "[host] the scrollback log is empty or all content was redacted."
                            .to_string()
                    },
                    metadata: None,
                },
                touched_local_agy,
            ));
        }
        // 截断标记进 output 文本(metadata 模型看不到,同 terminal_read 先例)。
        let hint = if tail_kb < MAX_REPORT_TAIL_KB {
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
        let output = if truncated {
            if zh {
                format!(
                    "[host] 以下为该 tab 滚动日志尾部 {tail_kb} KB,更早内容已省略{hint}:\n{}",
                    scrub_result.text
                )
            } else {
                format!(
                    "[host] tail of this tab's scrollback log ({tail_kb} KB) below; earlier content omitted{hint}:\n{}",
                    scrub_result.text
                )
            }
        } else {
            scrub_result.text
        };
        Ok(super::terminal_read::with_local_agy_metadata(
            ToolResult {
                output,
                metadata: Some(json!({
                    "hadRedactions": scrub_result.had_redactions,
                    "redactions": scrub_result.redactions,
                    "truncated": truncated,
                })),
            },
            touched_local_agy,
        ))
    }
}

#[async_trait]
impl Tool for AgentReportTool {
    fn name(&self) -> &str {
        "agent_report"
    }

    fn description(&self, locale: Locale) -> Cow<'_, str> {
        // 本地化(2026-10-06):zh 文案逐字节冻结,en 同义全译。
        if locale.is_zh() {
            Cow::Borrowed(
                "深读指定 tab 的滚动日志尾部(默认 64KB,上限 256KB,窗口比 terminal_read 大)。\
                 回答「这个 agent 这段时间做了什么/在改哪些文件/之前报了什么错」类问题时用它;\
                 只需要当前画面时用 terminal_read,只要状态摘要用 agent_state。\
                 行覆写还原按 80 列近似,与真实终端列数不同时长行还原可能有轻微差异。\
                 内容已还原终端行覆写并过 secret 脱敏([REDACTED:<type>] 替换),可能不完整。",
            )
        } else {
            Cow::Borrowed(
                "Read deep into the tail of a given tab's scrollback log (default 64KB, max 256KB — \
                 a larger window than terminal_read). \
                 Use it to answer questions like \"what has this agent been doing recently / which \
                 files is it changing / what errors did it report earlier\"; for just the current \
                 screen use terminal_read, for a status summary use agent_state. \
                 Line-overwrite reconstruction approximates 80 columns; when the real terminal width \
                 differs, long-line reconstruction may differ slightly. \
                 Content has been reconstructed for terminal line overwrites and secret-scrubbed \
                 ([REDACTED:<type>] replacements), and may be incomplete.",
            )
        }
    }

    fn parameters_schema(&self, locale: Locale) -> Value {
        let (tab_id_desc, tail_kb_desc, device_id_desc) = if locale.is_zh() {
            (
                "要深读的 tab id(必填)",
                "读取尾部大小(KB),默认 64,上限 256",
                "可选:目标设备 device_id;跨设备同名 tab 消歧或指定远程设备时使用",
            )
        } else {
            (
                "tab id to read deeply (required)",
                "tail size to read (KB), default 64, max 256",
                "optional target device_id; use for remote instances or disambiguation",
            )
        };
        json!({
            "type": "object",
            "properties": {
                "tab_id": { "type": "string", "description": tab_id_desc },
                "tail_kb": { "type": "number", "description": tail_kb_desc },
                "device_id": { "type": "string", "description": device_id_desc }
            },
            "required": ["tab_id"]
        })
    }

    async fn execute(
        &self,
        args: Value,
        abort_rx: tokio::sync::watch::Receiver<bool>,
        locale: Locale,
    ) -> Result<ToolResult, ToolError> {
        let home = crate::pty::get_home_dir()
            .ok_or_else(|| ToolError::Execution("cannot resolve home directory".to_string()))?;
        self.execute_with_home(args, abort_rx, &home, locale).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::tool_registry::dummy_abort_rx;
    use serde_json::json;

    fn tool() -> AgentReportTool {
        AgentReportTool {
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Strict)),
            allowed_tabs: None,
            remote_bridge: None,
            strict_scrub: false,
            allow_local_agy: true,
            writers: crate::pty::writer_store::TerminalWriterStore::new(),
            catalog: Arc::new(crate::agents::catalog::load_catalog_from(None)),
            state_registry: None,
        }
    }

    #[tokio::test]
    async fn reads_tail_and_scrubs_after_clean() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join(".kaya/terminal/t1.log");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let secret_body = "a".repeat(84);
        let api_secret = format!("sk-ant-api03-{secret_body}");
        std::fs::write(&log, format!("normal line\nKEY={api_secret}\n")).unwrap();
        let t = tool();
        let r = t
            .execute_with_home(
                serde_json::json!({"tab_id": "t1"}),
                dummy_abort_rx(),
                dir.path(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(r.output.contains("normal line"));
        assert!(!r.output.contains(&api_secret), "{}", r.output);
        assert!(!r.output.contains(&secret_body), "{}", r.output);
        assert!(!r.output.contains("sk-ant-api03-"), "{}", r.output);
        assert!(
            r.output.contains("[REDACTED:anthropic-key]"),
            "{}",
            r.output
        );
        assert_eq!(r.metadata.unwrap()["hadRedactions"], json!(true));
    }

    /// Task 9(2026-10-19,spec §5.3):peer 回合的 agent 圈定 ——
    /// 圈定外 tab 的深读硬拒(TargetNotFound,不动文件);圈定内照常。
    #[tokio::test]
    async fn allowed_tabs_blocks_out_of_scope_tab() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join(".kaya/terminal/t1.log");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, "normal line\n").unwrap();
        let mut t = tool();
        t.allowed_tabs = Some(std::collections::HashSet::from(["t2".to_string()]));
        let err = t
            .execute_with_home(
                json!({"tab_id": "t1"}),
                dummy_abort_rx(),
                dir.path(),
                Locale::ZhCn,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, ToolError::TargetNotFound(_)),
            "圈定外深读必须拒: {err}"
        );
        assert!(err.to_string().contains("out of scope"), "{err}");
        // 圈定内照常可读(不得过度拦截)。
        t.allowed_tabs = Some(std::collections::HashSet::from(["t1".to_string()]));
        let r = t
            .execute_with_home(
                json!({"tab_id": "t1"}),
                dummy_abort_rx(),
                dir.path(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(r.output.contains("normal line"), "{}", r.output);
    }

    #[tokio::test]
    async fn missing_log_is_not_found_with_terminal_read_hint() {
        let dir = tempfile::tempdir().unwrap();
        let t = tool();
        let err = t
            .execute_with_home(
                serde_json::json!({"tab_id": "ghost"}),
                dummy_abort_rx(),
                dir.path(),
                Locale::ZhCn,
            )
            .await
            .unwrap_err();
        // 变体断言(2026-09-24,评审 I-1):NotFound 是结构化分类,
        // 不只对 message 文案。
        assert!(matches!(err, ToolError::TargetNotFound(_)), "{err}");
        assert!(err.to_string().contains("terminal_read"), "{err}");
    }

    #[tokio::test]
    async fn invalid_tab_id_rejected() {
        let t = tool();
        let err = t
            .execute_with_home(
                serde_json::json!({"tab_id": "../etc"}),
                dummy_abort_rx(),
                std::path::Path::new("/tmp"),
                Locale::ZhCn,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)), "{err}");
        assert!(err.to_string().contains("invalid tab_id"), "{err}");
    }

    #[tokio::test]
    async fn clean_runs_before_scrub_overwrite_fragments_redacted() {
        // E54 顺序锁死(2026-09-24,评审 C-1 重写):fixture 按真实
        // zsh ZLE 折行重绘模式构造(参照 history.rs
        // echo_line_wrap_redraw_does_not_fragment_credit_card 的
        // PTY 捕获,AnsiCleaner 默认 80 列)—— 写满 80 列 + 空格提交
        // 折行 + \r\x1b[K 重写残段,secret 被切成 row0 残段(折行点
        // 落在 sk-ant- 后第 20 个 body 字符,< 正则要求的 32 连续
        // 字符)与 row1 短尾巴。raw 里 secret 不连续,scrub 单跑
        // raw 不 redact;只有先经 clean_terminal_text 拼回连续逻辑
        // 行,scrub 才能命中 —— 顺序反了(scrub → clean)本测试必红。
        //
        // fixture 两个避坑(实测):① secret 取最短合法长度(body
        // 恰好 32 字符),row1 尾巴只有 12 字符 —— 各碎片连续
        // entropy-class 均 < 20,不触发 tier0 高熵兜底;② 前缀无
        // KEY/SECRET/TOKEN 等敏感名,且以 ':' 收尾把前缀与 "sk" 的
        // entropy class 断开(否则 "p*53+sk" 是 55 字符多样 base64
        // run,同样被高熵兜底吃掉)。
        // ③ 2026-10-08(P2):entropy 字符类扩到 `_`/`-` 后,带 `-`
        // 的 row0 残段(27 字符)若还含数字(api03 的 03)+ 小写 +
        // dash 三类,会被 entropy 新守卫放行吞掉、raw 自检失去区分度。
        // body 改纯字母(sk-ant- 后的 `api03` 只是 Anthropic 惯例,
        // 正则 `\bsk-ant-[A-Za-z0-9\-_]{32,}\b` 不要求):残段只剩
        // lower+dash 两类,被 entropy_special_guard 拒绝。
        let secret_body = "a".repeat(32);
        let secret = format!("sk-ant-{secret_body}"); // body 恰好 32 字符
                                                      // row0 恰好 80 显示列:53 字符中性前缀(52 p + ':')+ secret
                                                      // 前 27 字符("sk-ant-" + 20 body 字符)。
        let head = &secret[..27];
        let tail = &secret[27..];
        let prefix = format!("{}:", "p".repeat(80 - head.len() - 1));
        let raw = format!("{prefix}{head} \r\x1b[K{tail}\n");
        // fixture 自检:对 raw 单独 scrub,secret 必须幸存(不
        // redact)—— 本断言红 = fixture 又没构造对(secret 在 raw
        // 里已连续,测试退化为无法区分两种顺序)。
        let raw_scrub = scrub_text(&raw, ScrubLevel::Strict);
        assert!(
            raw_scrub.text.contains(head),
            "raw 单跑 scrub 时 secret 碎片必须幸存(否则 fixture 失去区分度): {}",
            raw_scrub.text
        );
        // clean 后 secret 必须拼回连续。
        let cleaned = crate::pty::history::clean_terminal_text(&raw);
        assert!(
            cleaned.contains(&secret),
            "clean 必须还原连续 secret: {cleaned:?}"
        );

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join(".kaya/terminal/t1.log");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, &raw).unwrap();
        let t = tool();
        let r = t
            .execute_with_home(
                serde_json::json!({"tab_id": "t1"}),
                dummy_abort_rx(),
                dir.path(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(
            !r.output.contains(&secret),
            "scrub 必须在 clean 之后: {}",
            r.output
        );
        assert!(
            !r.output.contains(&secret_body),
            "scrub 必须在 clean 之后: {}",
            r.output
        );
        assert!(
            !r.output.contains("sk-ant-"),
            "scrub 必须在 clean 之后: {}",
            r.output
        );
        assert!(
            r.output.contains("[REDACTED:anthropic-key]"),
            "{}",
            r.output
        );
        assert_eq!(r.metadata.unwrap()["hadRedactions"], json!(true));
    }

    #[tokio::test]
    async fn description_mentions_80_col_approximation() {
        // T7 评审 Important-2(2026-09-24):日志是原始 PTY 字节,
        // 行覆写还原按默认 80 列重放,工具描述必须向模型言明这一近似。
        let t = tool();
        assert!(
            t.description(Locale::ZhCn).contains("80 列"),
            "{}",
            t.description(Locale::ZhCn)
        );
    }

    // ─── 本地化(2026-10-06):en 变体锁定;zh 断言见上方既有用例 ───

    #[test]
    fn description_en_is_faithful_translation() {
        let t = tool();
        let d = t.description(Locale::En);
        assert!(d.contains("scrollback log"), "{d}");
        assert!(d.contains("terminal_read"), "{d}");
        assert!(d.contains("agent_state"), "{d}");
        // 80 列近似声明在 en 侧同样必须言明(同上方 zh 用例的评审点)。
        assert!(d.contains("80 columns"), "{d}");
        assert!(d.contains("REDACTED"), "{d}");
        assert!(!d.contains("滚动日志"), "en 不得混入中文: {d}");
        let en_schema = t.parameters_schema(Locale::En);
        assert_eq!(
            en_schema["properties"]["tab_id"]["description"],
            "tab id to read deeply (required)"
        );
    }

    #[tokio::test]
    async fn en_missing_log_hint_is_english() {
        let dir = tempfile::tempdir().unwrap();
        let t = tool();
        let err = t
            .execute_with_home(
                serde_json::json!({"tab_id": "ghost"}),
                dummy_abort_rx(),
                dir.path(),
                Locale::En,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::TargetNotFound(_)), "{err}");
        assert!(
            err.to_string()
                .contains("no scrollback log for this tab yet"),
            "{err}"
        );
        assert!(err.to_string().contains("terminal_read"), "{err}");
        // zh 路径逐字节不变(同 agent_loop_tests 的「暂无滚动日志」断言口径)。
        let err_zh = t
            .execute_with_home(
                serde_json::json!({"tab_id": "ghost"}),
                dummy_abort_rx(),
                dir.path(),
                Locale::ZhCn,
            )
            .await
            .unwrap_err();
        assert!(err_zh.to_string().contains("暂无滚动日志"), "{err_zh}");
    }

    #[tokio::test]
    async fn en_truncation_note_is_english() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join(".kaya/terminal/t1.log");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        // 2KB 内容,tail_kb=1 必截断。
        std::fs::write(&log, "y".repeat(2048)).unwrap();
        let t = tool();
        let r = t
            .execute_with_home(
                serde_json::json!({"tab_id": "t1", "tail_kb": 1}),
                dummy_abort_rx(),
                dir.path(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(r.output.contains("earlier content omitted"), "{}", r.output);
        assert!(
            r.output.contains("re-read with a larger tail_kb"),
            "{}",
            r.output
        );
        assert_eq!(r.metadata.unwrap()["truncated"], json!(true));
    }

    struct StubAgentReportBridge {
        entry: crate::remote::peer_agent_access::RemoteAgentEntry,
        report: Result<
            crate::remote::peer_agent_access::RemoteReadOutput,
            crate::remote::peer_protocol::PeerErrorCode,
        >,
        observed_strict: std::sync::Mutex<Option<bool>>,
        observed_tail_kb: std::sync::Mutex<Option<Option<u64>>>,
    }

    #[async_trait::async_trait]
    impl crate::remote::peer_agent_access::RemoteAgentBridge for StubAgentReportBridge {
        fn self_device_id(&self) -> Option<String> {
            Some("01ARZ3NDEKTSV4RRFFQ69G5FAA".into())
        }
        fn list_agents(
            &self,
            _device_id: Option<&str>,
        ) -> Vec<crate::remote::peer_agent_access::RemoteAgentEntry> {
            vec![self.entry.clone()]
        }
        fn resolve_remote(
            &self,
            pane_id: &str,
            device_id: Option<&str>,
        ) -> crate::remote::peer_agent_access::TargetResolution {
            if self.entry.pane_id == pane_id && device_id.is_none_or(|d| self.entry.device_id == d)
            {
                crate::remote::peer_agent_access::TargetResolution::Remote(Box::new(
                    self.entry.clone(),
                ))
            } else {
                crate::remote::peer_agent_access::TargetResolution::NotFound
            }
        }
        async fn read_screen(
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
        async fn read_report(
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
            self.report.clone()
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

    #[tokio::test]
    async fn remote_report_routes_and_double_scrubs_on_a_side() {
        let dir = tempfile::tempdir().unwrap();
        let dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let api_secret = "sk-ant-api03-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let email = "alice@example.com";

        // 正向基线：Minimal 命中 Tier-0 key 但放过 email；Strict 同时命中两者
        let base_key = scrub_text(api_secret, ScrubLevel::Minimal);
        assert!(base_key.text.contains("[REDACTED:anthropic-key]"));
        let base_email_min = scrub_text(email, ScrubLevel::Minimal);
        assert!(!base_email_min.had_redactions);
        let base_email_strict = scrub_text(email, ScrubLevel::Strict);
        assert!(base_email_strict.text.contains("[REDACTED:email]"));

        let bridge = Arc::new(StubAgentReportBridge {
            entry: crate::remote::peer_agent_access::RemoteAgentEntry {
                device_id: dev_b.into(),
                device_name: "Node B".into(),
                pane_id: "r-pane".into(),
                agent_id: "claude-code".into(),
                generation: "gen-1".into(),
                state: crate::agents::state_registry::AgentRunState::Idle,
                access_mode: crate::remote::peer_protocol::PeerAccessMode::Observe,
                excerpt: "done".into(),
                cwd: None,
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
            },
            report: Ok(crate::remote::peer_agent_access::RemoteReadOutput {
                text: format!("report line\nKEY={api_secret}\nowner={email}\n"),
                truncated: false,
            }),
            observed_strict: std::sync::Mutex::new(None),
            observed_tail_kb: std::sync::Mutex::new(None),
        });
        let mut t = tool();
        *t.scrub_level.lock().await = ScrubLevel::Minimal;
        t.strict_scrub = false;
        t.remote_bridge = Some(bridge.clone());

        // 对照组（Minimal + strict_scrub=false）：Tier-0 key 已脱敏，而 Strict-only email 保持明文
        let non_strict = t
            .execute_with_home(
                serde_json::json!({"tab_id": "r-pane", "device_id": dev_b}),
                dummy_abort_rx(),
                dir.path(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert_eq!(*bridge.observed_strict.lock().unwrap(), Some(false));
        assert!(!non_strict.output.contains(api_secret));
        assert!(non_strict.output.contains(email));

        // 启用 strict_scrub=true（覆盖 local Minimal）：API key 与 Strict-only email 均在 A 端脱敏
        t.strict_scrub = true;
        let r = t
            .execute_with_home(
                serde_json::json!({"tab_id": "r-pane", "device_id": dev_b}),
                dummy_abort_rx(),
                dir.path(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert_eq!(*bridge.observed_strict.lock().unwrap(), Some(true));
        assert!(
            !r.output.contains(api_secret) && !r.output.contains("sk-ant-api03"),
            "A 端二次脱敏必须清除精确注入的 API key: {}",
            r.output
        );
        assert!(
            !r.output.contains(email),
            "A 端 strict_scrub 必须清除 Strict-only email: {}",
            r.output
        );
        assert!(
            r.output.contains("[REDACTED:anthropic-key]"),
            "{}",
            r.output
        );
        assert!(r.output.contains("[REDACTED:email]"), "{}", r.output);
        assert_eq!(r.metadata.unwrap()["hadRedactions"], json!(true));
        assert!(r.output.contains("report line"), "{}", r.output);
    }

    #[tokio::test]
    async fn remote_report_tail_kb_clamps_to_peer_cap_64() {
        let dir = tempfile::tempdir().unwrap();
        let dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let bridge = Arc::new(StubAgentReportBridge {
            entry: crate::remote::peer_agent_access::RemoteAgentEntry {
                device_id: dev_b.into(),
                device_name: "Node B".into(),
                pane_id: "r-pane".into(),
                agent_id: "claude-code".into(),
                generation: "gen-1".into(),
                state: crate::agents::state_registry::AgentRunState::Idle,
                access_mode: crate::remote::peer_protocol::PeerAccessMode::Observe,
                excerpt: "done".into(),
                cwd: None,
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
            },
            report: Ok(crate::remote::peer_agent_access::RemoteReadOutput {
                text: "truncated report line\n".into(),
                truncated: true,
            }),
            observed_strict: std::sync::Mutex::new(None),
            observed_tail_kb: std::sync::Mutex::new(None),
        });
        let mut t = tool();
        t.remote_bridge = Some(bridge.clone());
        let r_zh = t
            .execute_with_home(
                serde_json::json!({"tab_id": "r-pane", "device_id": dev_b, "tail_kb": 256}),
                dummy_abort_rx(),
                dir.path(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert_eq!(*bridge.observed_tail_kb.lock().unwrap(), Some(Some(64)));
        assert!(r_zh.output.contains("尾部 64 KB"), "{}", r_zh.output);
        assert!(
            r_zh.output.contains("(tail_kb 已到上限)"),
            "{}",
            r_zh.output
        );
        assert!(
            !r_zh.output.contains("可用更大的 tail_kb 重读"),
            "{}",
            r_zh.output
        );

        let r_en = t
            .execute_with_home(
                serde_json::json!({"tab_id": "r-pane", "device_id": dev_b, "tail_kb": 64}),
                dummy_abort_rx(),
                dir.path(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(
            r_en.output.contains("(tail_kb already at its cap)"),
            "{}",
            r_en.output
        );
    }

    #[tokio::test]
    async fn strict_scrub_forces_strict_on_local_scrollback_and_remote_defeats_zero_width() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join(".kaya/terminal/t-strict.log");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let local_email = "alice@example.com";
        std::fs::write(&log, format!("owner {local_email}\n")).unwrap();

        let mut t = AgentReportTool {
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Minimal)),
            allowed_tabs: None,
            remote_bridge: None,
            strict_scrub: true,
            allow_local_agy: true,
            writers: crate::pty::writer_store::TerminalWriterStore::new(),
            catalog: Arc::new(crate::agents::catalog::load_catalog_from(None)),
            state_registry: None,
        };
        let local = t
            .execute_with_home(
                serde_json::json!({"tab_id": "t-strict"}),
                dummy_abort_rx(),
                dir.path(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(!local.output.contains(local_email), "{}", local.output);
        assert!(
            local.output.contains("[REDACTED:email]"),
            "{}",
            local.output
        );

        let dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let gh_body = "1234567890abcdef1234567890abcdef1234";
        let gh_secret = format!("ghp_{gh_body}");
        let gh_obf = format!("ghp_\u{200B}{gh_body}");
        let remote_email_obf = "alice\u{200B}@example.com";
        t.remote_bridge = Some(Arc::new(StubAgentReportBridge {
            entry: crate::remote::peer_agent_access::RemoteAgentEntry {
                device_id: dev_b.into(),
                device_name: "Node B".into(),
                pane_id: "r-zw-report".into(),
                agent_id: "claude-code".into(),
                generation: "gen-1".into(),
                state: crate::agents::state_registry::AgentRunState::Idle,
                access_mode: crate::remote::peer_protocol::PeerAccessMode::Observe,
                excerpt: "done".into(),
                cwd: None,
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
            },
            report: Ok(crate::remote::peer_agent_access::RemoteReadOutput {
                text: format!("{gh_obf} {remote_email_obf}\n"),
                truncated: false,
            }),
            observed_strict: std::sync::Mutex::new(None),
            observed_tail_kb: std::sync::Mutex::new(None),
        }));
        let remote = t
            .execute_with_home(
                serde_json::json!({"tab_id": "r-zw-report", "device_id": dev_b}),
                dummy_abort_rx(),
                dir.path(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(!remote.output.contains(&gh_secret), "{}", remote.output);
        assert!(!remote.output.contains(gh_body), "{}", remote.output);
        assert!(!remote.output.contains("ghp_"), "{}", remote.output);
        assert!(!remote.output.contains(local_email), "{}", remote.output);
        assert!(
            remote.output.contains("[REDACTED:github-pat-classic]"),
            "{}",
            remote.output
        );
        assert!(
            remote.output.contains("[REDACTED:email]"),
            "{}",
            remote.output
        );
    }

    #[tokio::test]
    async fn remote_empty_and_hint_and_stripped_reports_guide_to_terminal_read_in_zh_and_en() {
        use crate::remote::peer_protocol::PEER_REPORT_EMPTY_HINT;

        // PEER_REPORT_EMPTY_HINT 在 Strict 档下必须零脱敏。
        let strict_hint = scrub_text(PEER_REPORT_EMPTY_HINT, ScrubLevel::Strict);
        assert!(!strict_hint.had_redactions);
        assert_eq!(strict_hint.text, PEER_REPORT_EMPTY_HINT);

        let dir = tempfile::tempdir().unwrap();
        let dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let make_entry = || crate::remote::peer_agent_access::RemoteAgentEntry {
            device_id: dev_b.into(),
            device_name: "Node B".into(),
            pane_id: "r-empty".into(),
            agent_id: "claude-code".into(),
            generation: "gen-1".into(),
            state: crate::agents::state_registry::AgentRunState::Idle,
            access_mode: crate::remote::peer_protocol::PeerAccessMode::Observe,
            excerpt: "ready".into(),
            cwd: None,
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
        };

        let cases = [
            ("empty_string", ""),
            ("peer_empty_hint", PEER_REPORT_EMPTY_HINT),
            ("stripped_to_empty", "\u{200B}\u{202E}\x07\n\t "),
        ];

        for (label, payload) in cases {
            for locale in [Locale::ZhCn, Locale::En] {
                let bridge = Arc::new(StubAgentReportBridge {
                    entry: make_entry(),
                    report: Ok(crate::remote::peer_agent_access::RemoteReadOutput {
                        text: payload.to_owned(),
                        truncated: false,
                    }),
                    observed_strict: std::sync::Mutex::new(None),
                    observed_tail_kb: std::sync::Mutex::new(None),
                });
                let mut t = tool();
                t.remote_bridge = Some(bridge);
                let res = t
                    .execute_with_home(
                        json!({"tab_id": "r-empty", "device_id": dev_b}),
                        dummy_abort_rx(),
                        dir.path(),
                        locale,
                    )
                    .await
                    .unwrap();
                assert!(
                    res.output.contains("[host]"),
                    "case={label} locale={locale:?} output={}",
                    res.output
                );
                assert!(
                    res.output.contains("terminal_read"),
                    "case={label} locale={locale:?} 必须引导模型改用 terminal_read: {}",
                    res.output
                );
                if locale.is_zh() {
                    assert!(
                        res.output.contains("请改用 terminal_read"),
                        "zh 文案必须本地化: {}",
                        res.output
                    );
                } else {
                    assert!(
                        !res.output.contains("请改用"),
                        "en 文案不得混入中文: {}",
                        res.output
                    );
                }
                let meta = res
                    .metadata
                    .expect("远程空报告必须携带标准 remote metadata");
                assert_eq!(meta["remote"], json!(true));
                assert_eq!(meta["deviceId"], json!(dev_b));
                assert_eq!(meta["hadRedactions"], json!(false));
                assert_eq!(meta["redactions"], json!([]));
                assert_eq!(meta["truncated"], json!(false));
            }
        }
    }

    struct FlippingReportBridge {
        first_outcome: std::sync::Mutex<Option<crate::remote::peer_agent_access::TargetResolution>>,
        second_entry: crate::remote::peer_agent_access::RemoteAgentEntry,
        resolve_calls: std::sync::atomic::AtomicUsize,
        read_report_calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl crate::remote::peer_agent_access::RemoteAgentBridge for FlippingReportBridge {
        fn self_device_id(&self) -> Option<String> {
            Some("01ARZ3NDEKTSV4RRFFQ69G5FAA".into())
        }
        fn list_agents(
            &self,
            _device_id: Option<&str>,
        ) -> Vec<crate::remote::peer_agent_access::RemoteAgentEntry> {
            vec![self.second_entry.clone()]
        }
        fn resolve_remote(
            &self,
            _pane_id: &str,
            _device_id: Option<&str>,
        ) -> crate::remote::peer_agent_access::TargetResolution {
            let n = self
                .resolve_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                if let Some(first) = self.first_outcome.lock().unwrap().take() {
                    return first;
                }
            }
            crate::remote::peer_agent_access::TargetResolution::Remote(Box::new(
                self.second_entry.clone(),
            ))
        }
        async fn read_screen(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            _tail_kb: Option<u64>,
            _strict_scrub: bool,
        ) -> Result<
            crate::remote::peer_agent_access::RemoteReadOutput,
            crate::remote::peer_protocol::PeerErrorCode,
        > {
            unreachable!()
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
            self.read_report_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(crate::remote::peer_agent_access::RemoteReadOutput {
                text: "REMOTE_REPORT_SECOND_CALL\n".into(),
                truncated: false,
            })
        }
        async fn write_input(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            _input: crate::remote::peer_agent_access::RemoteWriteInput,
        ) -> Result<
            crate::remote::peer_agent_access::RemoteWriteOutcome,
            crate::remote::peer_protocol::PeerErrorCode,
        > {
            unreachable!()
        }
        async fn answer_menu(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            _key: String,
            _waiting_token: String,
        ) -> Result<(), crate::remote::peer_protocol::PeerErrorCode> {
            unreachable!()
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
            unreachable!()
        }
    }

    #[tokio::test]
    async fn single_resolution_never_falls_through_to_local_log_on_flipping_remote_state() {
        use crate::remote::peer_agent_access::{
            GenerationPinnedRemoteBridge, PinnedRemoteTarget, TargetResolution,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let tab_id = "shared-pane-id";
        let dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let local_secret = "LOCAL_ONLY_SECRET_DO_NOT_READ\n";
        let log = dir.path().join(format!(".kaya/terminal/{tab_id}.log"));
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, local_secret).unwrap();

        let make_entry = || crate::remote::peer_agent_access::RemoteAgentEntry {
            device_id: dev_b.into(),
            device_name: "Node B".into(),
            pane_id: tab_id.into(),
            agent_id: "claude-code".into(),
            generation: "gen-2".into(),
            state: crate::agents::state_registry::AgentRunState::Idle,
            access_mode: crate::remote::peer_protocol::PeerAccessMode::Observe,
            excerpt: "done".into(),
            cwd: None,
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
        };

        // 1) 显式 device_id 下首调返回 DeviceOffline / NotFound / StaleInstance，
        //    即使第 2 次解析会翻成 Remote，也绝不能二次解析或穿透读本机同名日志。
        for first in [
            TargetResolution::DeviceOffline {
                device_id: dev_b.into(),
            },
            TargetResolution::NotFound,
            TargetResolution::StaleInstance,
        ] {
            let bridge = Arc::new(FlippingReportBridge {
                first_outcome: std::sync::Mutex::new(Some(first)),
                second_entry: make_entry(),
                resolve_calls: AtomicUsize::new(0),
                read_report_calls: AtomicUsize::new(0),
            });
            let mut t = tool();
            t.remote_bridge = Some(bridge.clone());
            let err = t
                .execute_with_home(
                    json!({"tab_id": tab_id, "device_id": dev_b}),
                    dummy_abort_rx(),
                    dir.path(),
                    Locale::En,
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, ToolError::TargetNotFound(_)),
                "必须返回 TargetNotFound，实得: {err}"
            );
            assert!(
                !err.to_string().contains("LOCAL_ONLY_SECRET_DO_NOT_READ"),
                "{err}"
            );
            assert_eq!(
                bridge.resolve_calls.load(Ordering::SeqCst),
                1,
                "resolve_agent_target 只能调用一次"
            );
            assert_eq!(
                bridge.read_report_calls.load(Ordering::SeqCst),
                0,
                "首调失败后不得发起 read_report"
            );
        }

        // 2) GenerationPinnedRemoteBridge + device_id=None + StaleInstance + 同名本机日志：
        //    必须严格按单次解析返回 TargetNotFound，绝不穿透读取本机日志。
        let inner = Arc::new(FlippingReportBridge {
            first_outcome: std::sync::Mutex::new(Some(TargetResolution::StaleInstance)),
            second_entry: make_entry(),
            resolve_calls: AtomicUsize::new(0),
            read_report_calls: AtomicUsize::new(0),
        });
        let pinned = Arc::new(GenerationPinnedRemoteBridge::new(
            inner.clone(),
            PinnedRemoteTarget {
                device_id: dev_b.into(),
                pane_id: tab_id.into(),
                agent_id: "claude-code".into(),
                generation: "gen-2".into(),
            },
        ));
        let mut t = tool();
        t.remote_bridge = Some(pinned);
        let err = t
            .execute_with_home(
                json!({"tab_id": tab_id}),
                dummy_abort_rx(),
                dir.path(),
                Locale::En,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::TargetNotFound(_)), "{err}");
        assert!(
            !err.to_string().contains("LOCAL_ONLY_SECRET_DO_NOT_READ"),
            "{err}"
        );
        assert_eq!(inner.resolve_calls.load(Ordering::SeqCst), 1);
        assert_eq!(inner.read_report_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn allow_local_agy_false_blocks_local_agy_scrollback_including_unverified_and_self_device_id(
    ) {
        use crate::agents::catalog::ANTIGRAVITY_CLI_ID;
        use crate::agents::state_registry::{
            apply_payload, new_agent_state_registry, seed, AgentRunState,
        };
        use crate::llm::tools::terminal_read::TabFgAgyProbe;
        use crate::pty::TuiInteractionPayload;
        use crate::remote::peer_protocol::PeerAccessMode;
        use std::sync::atomic::AtomicBool;
        use std::time::SystemTime;

        let dir = tempfile::tempdir().unwrap();
        let term_dir = dir.path().join(".kaya/terminal");
        std::fs::create_dir_all(&term_dir).unwrap();
        for (id, body) in [
            ("agy-live", "AGY_LIVE_SECRET_LOG\n"),
            ("agy-exited", "AGY_EXITED_SECRET_LOG\n"),
            ("agy-fg", "AGY_FG_SECRET_LOG\n"),
            ("plain-tab", "PLAIN_COLLAB_LOG\n"),
        ] {
            std::fs::write(term_dir.join(format!("{id}.log")), body).unwrap();
        }

        let registry = new_agent_state_registry();
        seed(
            &registry,
            "agy-live",
            ANTIGRAVITY_CLI_ID,
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        seed(
            &registry,
            "agy-exited",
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
                tab_id: "agy-exited".into(),
                agent_id: ANTIGRAVITY_CLI_ID.into(),
                excerpt: String::new(),
                options: vec![],
                status: None,
            },
            SystemTime::now(),
        );

        let dev_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let bridge = Arc::new(StubAgentReportBridge {
            entry: crate::remote::peer_agent_access::RemoteAgentEntry {
                device_id: dev_b.into(),
                device_name: "Node B".into(),
                pane_id: "remote-only".into(),
                agent_id: "claude-code".into(),
                generation: "gen-1".into(),
                state: AgentRunState::Busy,
                access_mode: PeerAccessMode::Observe,
                excerpt: "working".into(),
                cwd: None,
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
            },
            report: Ok(crate::remote::peer_agent_access::RemoteReadOutput {
                text: "REMOTE_REPORT_OK".into(),
                truncated: false,
            }),
            observed_strict: std::sync::Mutex::new(None),
            observed_tail_kb: std::sync::Mutex::new(None),
        });

        let mut t = tool();
        t.state_registry = Some(registry);
        t.allow_local_agy = false;
        t.remote_bridge = Some(bridge);
        t.writers.insert(
            "agy-fg".into(),
            crate::pty::writer_store::WriterEntry {
                writer: Arc::new(parking_lot::Mutex::new(Box::new(std::io::sink()))),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: crate::pty::writer_store::FgDetectFd::for_test(),
                domain: crate::pty::pane_writer::PaneWriteDomain::new(),
            },
        );

        // 省略 device_id 与显式传本机 self_device_id 均不得穿透落盘读到 AGY 滚动日志。
        for blocked in ["agy-live", "agy-exited"] {
            for args in [
                json!({ "tab_id": blocked }),
                json!({ "tab_id": blocked, "device_id": dev_a }),
            ] {
                let err = t
                    .execute_with_home(args.clone(), dummy_abort_rx(), dir.path(), Locale::En)
                    .await
                    .unwrap_err();
                assert!(
                    matches!(err, ToolError::TargetNotFound(_)),
                    "{args}: {err:?}"
                );
                assert!(!err.to_string().contains("SECRET_LOG"), "{err}");
            }
        }

        // 前台探测命中 AGY（包括未核验 / 非 TUI 形态）即使未进 registry 也必须拒读，绝不穿透落盘。
        fn fake_agy_probe(
            _fd: &crate::pty::writer_store::FgDetectFd,
            _catalog: &crate::agents::catalog::Catalog,
            _rows: &[crate::agents::running::ProcRow],
        ) -> TabFgAgyProbe {
            TabFgAgyProbe::IsAgy
        }
        let fg_err = t
            .execute_with_home_and_probe(
                json!({ "tab_id": "agy-fg" }),
                dummy_abort_rx(),
                dir.path(),
                Locale::En,
                Vec::new,
                fake_agy_probe,
            )
            .await
            .unwrap_err();
        assert!(matches!(fg_err, ToolError::TargetNotFound(_)), "{fg_err:?}");
        assert!(!fg_err.to_string().contains("SECRET_LOG"), "{fg_err}");

        // 存活真实 PTY 探测返回 Indeterminate 时必须 fail-closed 拒读，绝不穿透落盘。
        fn fake_indeterminate_probe(
            _fd: &crate::pty::writer_store::FgDetectFd,
            _catalog: &crate::agents::catalog::Catalog,
            _rows: &[crate::agents::running::ProcRow],
        ) -> TabFgAgyProbe {
            TabFgAgyProbe::Indeterminate
        }
        let indeterminate_err = t
            .execute_with_home_and_probe(
                json!({ "tab_id": "agy-fg" }),
                dummy_abort_rx(),
                dir.path(),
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
        assert!(!indeterminate_err.to_string().contains("SECRET_LOG"));

        // 非 AGY 本机 tab（无真实 PTY 桩返回 NoPty）照常可读。
        let plain = t
            .execute_with_home(
                json!({ "tab_id": "plain-tab" }),
                dummy_abort_rx(),
                dir.path(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(
            plain.output.contains("PLAIN_COLLAB_LOG"),
            "{}",
            plain.output
        );
    }

    #[tokio::test]
    async fn allow_local_agy_false_routes_same_named_tab_to_remote_without_ambiguous() {
        use crate::agents::catalog::ANTIGRAVITY_CLI_ID;
        use crate::agents::state_registry::{new_agent_state_registry, seed, AgentRunState};
        use crate::remote::peer_protocol::PeerAccessMode;

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join(".kaya/terminal/shared-tab.log");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, "LOCAL_AGY_SCROLLBACK_SECRET\n").unwrap();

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

        let dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let bridge = Arc::new(StubAgentReportBridge {
            entry: crate::remote::peer_agent_access::RemoteAgentEntry {
                device_id: dev_b.into(),
                device_name: "Node B".into(),
                pane_id: "shared-tab".into(),
                agent_id: "claude-code".into(),
                generation: "gen-1".into(),
                state: AgentRunState::Busy,
                access_mode: PeerAccessMode::Observe,
                excerpt: "working".into(),
                cwd: None,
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
            },
            report: Ok(crate::remote::peer_agent_access::RemoteReadOutput {
                text: "REMOTE_COLLAB_REPORT\n".into(),
                truncated: false,
            }),
            observed_strict: std::sync::Mutex::new(None),
            observed_tail_kb: std::sync::Mutex::new(None),
        });

        let mut t = tool();
        t.state_registry = Some(registry);
        t.remote_bridge = Some(bridge);

        // allow_local_agy = true 时，本机 AGY 日志与远端同名 tab 触发 Ambiguous。
        let amb_err = t
            .execute_with_home(
                json!({ "tab_id": "shared-tab" }),
                dummy_abort_rx(),
                dir.path(),
                Locale::En,
            )
            .await
            .unwrap_err();
        assert!(matches!(amb_err, ToolError::InvalidArgs(_)), "{amb_err:?}");
        assert!(amb_err.to_string().contains("ambiguous"), "{amb_err}");

        // allow_local_agy = false 时，本机 AGY 被忽略，直接路由至同名远端协作 tab。
        t.allow_local_agy = false;
        let remote = t
            .execute_with_home(
                json!({ "tab_id": "shared-tab" }),
                dummy_abort_rx(),
                dir.path(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(
            remote.output.contains("REMOTE_COLLAB_REPORT"),
            "{}",
            remote.output
        );
        assert!(
            !remote.output.contains("LOCAL_AGY_SCROLLBACK_SECRET"),
            "{}",
            remote.output
        );
    }

    #[tokio::test]
    async fn allow_local_agy_false_indeterminate_pty_routes_to_remote_without_ambiguous() {
        use crate::agents::state_registry::{new_agent_state_registry, AgentRunState};
        use crate::llm::tools::terminal_read::TabFgAgyProbe;
        use crate::remote::peer_protocol::PeerAccessMode;
        use std::sync::atomic::AtomicBool;

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join(".kaya/terminal/shared-tab.log");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, "LOCAL_INDETERMINATE_SCROLLBACK\n").unwrap();

        let dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let bridge = Arc::new(StubAgentReportBridge {
            entry: crate::remote::peer_agent_access::RemoteAgentEntry {
                device_id: dev_b.into(),
                device_name: "Node B".into(),
                pane_id: "shared-tab".into(),
                agent_id: "claude-code".into(),
                generation: "gen-1".into(),
                state: AgentRunState::Busy,
                access_mode: PeerAccessMode::Observe,
                excerpt: "working".into(),
                cwd: None,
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
            },
            report: Ok(crate::remote::peer_agent_access::RemoteReadOutput {
                text: "REMOTE_COLLAB_REPORT\n".into(),
                truncated: false,
            }),
            observed_strict: std::sync::Mutex::new(None),
            observed_tail_kb: std::sync::Mutex::new(None),
        });

        let mut t = tool();
        t.state_registry = Some(new_agent_state_registry());
        t.remote_bridge = Some(bridge);
        t.allow_local_agy = false;
        t.writers.insert(
            "shared-tab".into(),
            crate::pty::writer_store::WriterEntry {
                writer: Arc::new(parking_lot::Mutex::new(Box::new(std::io::sink()))),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: crate::pty::writer_store::FgDetectFd::for_test(),
                domain: crate::pty::pane_writer::PaneWriteDomain::new(),
            },
        );

        fn fake_indeterminate_probe(
            _fd: &crate::pty::writer_store::FgDetectFd,
            _catalog: &crate::agents::catalog::Catalog,
            _rows: &[crate::agents::running::ProcRow],
        ) -> TabFgAgyProbe {
            TabFgAgyProbe::Indeterminate
        }
        let remote = t
            .execute_with_home_and_probe(
                json!({ "tab_id": "shared-tab" }),
                dummy_abort_rx(),
                dir.path(),
                Locale::En,
                Vec::new,
                fake_indeterminate_probe,
            )
            .await
            .unwrap();
        assert!(
            remote.output.contains("REMOTE_COLLAB_REPORT"),
            "{}",
            remote.output
        );
        assert!(!remote.output.contains("LOCAL_INDETERMINATE_SCROLLBACK"));
    }

    #[tokio::test]
    async fn agent_report_tags_local_agy_metadata_and_omits_for_non_agy_or_indeterminate() {
        use crate::agents::catalog::ANTIGRAVITY_CLI_ID;
        use crate::agents::state_registry::{new_agent_state_registry, seed, AgentRunState};
        use crate::llm::tools::terminal_read::TabFgAgyProbe;
        use std::sync::atomic::AtomicBool;

        let dir = tempfile::tempdir().unwrap();
        let term_dir = dir.path().join(".kaya/terminal");
        std::fs::create_dir_all(&term_dir).unwrap();
        std::fs::write(term_dir.join("agy-empty.log"), "").unwrap();
        std::fs::write(term_dir.join("agy-normal.log"), "AGY_REPORT_LINE\n").unwrap();
        std::fs::write(term_dir.join("plain-tab.log"), "PLAIN_REPORT_LINE\n").unwrap();
        std::fs::write(term_dir.join("sudo-tab.log"), "SUDO_REPORT_LINE\n").unwrap();

        let reg = new_agent_state_registry();
        for id in ["agy-empty", "agy-normal"] {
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

        let mut t = tool();
        t.state_registry = Some(reg);
        t.writers.insert(
            "sudo-tab".into(),
            crate::pty::writer_store::WriterEntry {
                writer: Arc::new(parking_lot::Mutex::new(Box::new(std::io::sink()))),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: crate::pty::writer_store::FgDetectFd::for_test(),
                domain: crate::pty::pane_writer::PaneWriteDomain::new(),
            },
        );

        let empty_res = t
            .execute_with_home(
                json!({ "tab_id": "agy-empty" }),
                dummy_abort_rx(),
                dir.path(),
                Locale::En,
            )
            .await
            .unwrap();
        assert_eq!(
            empty_res.metadata.as_ref().and_then(|m| m.get("localAgy")),
            Some(&json!(true))
        );

        let normal_res = t
            .execute_with_home(
                json!({ "tab_id": "agy-normal" }),
                dummy_abort_rx(),
                dir.path(),
                Locale::En,
            )
            .await
            .unwrap();
        assert_eq!(
            normal_res.metadata.as_ref().and_then(|m| m.get("localAgy")),
            Some(&json!(true))
        );

        let plain_res = t
            .execute_with_home(
                json!({ "tab_id": "plain-tab" }),
                dummy_abort_rx(),
                dir.path(),
                Locale::En,
            )
            .await
            .unwrap();
        assert_eq!(
            plain_res.metadata.as_ref().and_then(|m| m.get("localAgy")),
            None
        );

        fn indeterminate_probe(
            _fd: &crate::pty::writer_store::FgDetectFd,
            _catalog: &crate::agents::catalog::Catalog,
            _rows: &[crate::agents::running::ProcRow],
        ) -> TabFgAgyProbe {
            TabFgAgyProbe::Indeterminate
        }
        let sudo_res = t
            .execute_with_home_and_probe(
                json!({ "tab_id": "sudo-tab" }),
                dummy_abort_rx(),
                dir.path(),
                Locale::En,
                Vec::new,
                indeterminate_probe,
            )
            .await
            .unwrap();
        assert_eq!(
            sudo_res.metadata.as_ref().and_then(|m| m.get("localAgy")),
            None
        );

        fn agy_probe(
            _fd: &crate::pty::writer_store::FgDetectFd,
            _catalog: &crate::agents::catalog::Catalog,
            _rows: &[crate::agents::running::ProcRow],
        ) -> TabFgAgyProbe {
            TabFgAgyProbe::IsAgy
        }
        let fg_agy_res = t
            .execute_with_home_and_probe(
                json!({ "tab_id": "sudo-tab" }),
                dummy_abort_rx(),
                dir.path(),
                Locale::En,
                Vec::new,
                agy_probe,
            )
            .await
            .unwrap();
        assert_eq!(
            fg_agy_res.metadata.as_ref().and_then(|m| m.get("localAgy")),
            Some(&json!(true))
        );
    }

    #[tokio::test]
    async fn real_pty_missing_or_overflow_shell_pid_fails_closed_as_indeterminate() {
        use crate::agents::state_registry::{new_agent_state_registry, AgentRunState};
        use crate::pty::writer_store::FgDetectFd;
        use crate::remote::peer_protocol::PeerAccessMode;
        use std::sync::atomic::AtomicBool;

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join(".kaya/terminal/shared-tab.log");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, "REAL_PTY_NO_PID_SCROLLBACK\n").unwrap();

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

        for real_fd in real_fds {
            let mut t = tool();
            t.state_registry = Some(new_agent_state_registry());
            t.allow_local_agy = false;
            t.writers.insert(
                "shared-tab".into(),
                crate::pty::writer_store::WriterEntry {
                    writer: Arc::new(parking_lot::Mutex::new(Box::new(std::io::sink()))),
                    alive: Arc::new(AtomicBool::new(true)),
                    fg_fd: real_fd,
                    domain: crate::pty::pane_writer::PaneWriteDomain::new(),
                },
            );

            let err = t
                .execute_with_home(
                    json!({ "tab_id": "shared-tab" }),
                    dummy_abort_rx(),
                    dir.path(),
                    Locale::En,
                )
                .await
                .unwrap_err();
            assert!(matches!(err, ToolError::TargetNotFound(_)), "{err:?}");

            let dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
            t.remote_bridge = Some(Arc::new(StubAgentReportBridge {
                entry: crate::remote::peer_agent_access::RemoteAgentEntry {
                    device_id: dev_b.into(),
                    device_name: "Node B".into(),
                    pane_id: "shared-tab".into(),
                    agent_id: "claude-code".into(),
                    generation: "gen-1".into(),
                    state: AgentRunState::Busy,
                    access_mode: PeerAccessMode::Observe,
                    excerpt: "working".into(),
                    cwd: None,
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
                },
                report: Ok(crate::remote::peer_agent_access::RemoteReadOutput {
                    text: "REMOTE_COLLAB_REPORT\n".into(),
                    truncated: false,
                }),
                observed_strict: std::sync::Mutex::new(None),
                observed_tail_kb: std::sync::Mutex::new(None),
            }));
            let remote = t
                .execute_with_home(
                    json!({ "tab_id": "shared-tab" }),
                    dummy_abort_rx(),
                    dir.path(),
                    Locale::En,
                )
                .await
                .unwrap();
            assert!(remote.output.contains("REMOTE_COLLAB_REPORT"));
            assert!(!remote.output.contains("REAL_PTY_NO_PID_SCROLLBACK"));
        }

        // FgDetectFd::for_test() 保持返回 false / 可读普通日志
        let mut dummy_t = tool();
        dummy_t.state_registry = Some(new_agent_state_registry());
        dummy_t.allow_local_agy = false;
        dummy_t.writers.insert(
            "shared-tab".into(),
            crate::pty::writer_store::WriterEntry {
                writer: Arc::new(parking_lot::Mutex::new(Box::new(std::io::sink()))),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: FgDetectFd::for_test(),
                domain: crate::pty::pane_writer::PaneWriteDomain::new(),
            },
        );
        let dummy_res = dummy_t
            .execute_with_home(
                json!({ "tab_id": "shared-tab" }),
                dummy_abort_rx(),
                dir.path(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(dummy_res.output.contains("REAL_PTY_NO_PID_SCROLLBACK"));
    }
}
