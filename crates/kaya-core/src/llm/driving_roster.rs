// crates/kaya-core/src/llm/driving_roster.rs
//
//! 驾驶花名册(A 工作流, 2026-08-16):terminal_read 的 tab 清单增强——
//! 逐 tab 给出「前台是否白名单 AI CLI、是否已授权」,让模型做双关判定
//! (「任务清单」指 CLI 的功能还是 kaya 的)时不必盲探。
//! build_rows / fg_suffix 是纯函数,单测覆盖;ps_snapshot /
//! foreground_pgids 是 IO 薄壳,与 agents/running.rs 的 foreground_agent
//! 同一 precedent 不单测。

use crate::agents::catalog::Catalog;
use crate::agents::running::{match_foreground_verbose_in_pty, FgMatch, ProcRow, RunningAgent};
use crate::llm::control_grants::{is_granted, ControlGrantStore};
use crate::pty::writer_store::TerminalWriterStore;

/// 一个 tab 的输入:tab_id + 匹配起点(unix = 前台进程组 id;windows =
/// 会话 shell 子进程 pid,作子树根;无 writer 句柄 → None)。
pub struct TabInput {
    pub tab_id: String,
    pub pgid: Option<i32>,
    pub shell_pid: Option<i32>,
}

pub struct RosterRow {
    pub tab_id: String,
    /// 前台命中 collaborative 白名单或本地只读 AGY 的 agent;普通 shell / 非白名单 TUI 为 None。
    pub agent: Option<RunningAgent>,
    /// 授权有效 ⟺ (tab, agent, pid) 三元组命中 ControlGrantStore 且非只读。
    pub granted: bool,
    /// 只读感知 agent（例如本地 AGY CLI），不可写入、不可授权。
    pub read_only: bool,
}

/// 纯函数:pgid + ps 快照 → 每 tab 的 agent / 授权态。单测主战场。
/// 匹配语义 = 祖先链(unix 形态);Windows 调用点用 build_rows_for
/// (subtree=true)走子树匹配。
pub fn build_rows(
    inputs: &[TabInput],
    ps_rows: &[ProcRow],
    grants: &ControlGrantStore,
    catalog: &Catalog,
) -> Vec<RosterRow> {
    build_rows_for(false, inputs, ps_rows, grants, catalog)
}

/// 带匹配语义选择的 build_rows(2026-08-26,Windows 前台识别):
/// Unix 祖先链在本 tab 的 shell 停止;Windows 从会话 shell 向下 BFS。
/// 纯函数,两种语义都可在 mac host 单测。
pub fn build_rows_for(
    subtree: bool,
    inputs: &[TabInput],
    ps_rows: &[ProcRow],
    grants: &ControlGrantStore,
    catalog: &Catalog,
) -> Vec<RosterRow> {
    inputs
        .iter()
        .map(|t| {
            let agent = t.pgid.and_then(|pg| {
                match match_foreground_verbose_in_pty(
                    subtree,
                    Some(pg),
                    ps_rows,
                    catalog,
                    t.shell_pid,
                ) {
                    FgMatch::Agent(agent)
                        if catalog.supports_programmatic_input(&agent.agent_id) =>
                    {
                        Some(agent)
                    }
                    _ => None,
                }
            });
            let granted = agent
                .as_ref()
                .is_some_and(|a| is_granted(grants, &t.tab_id, &a.agent_id, a.pid));
            RosterRow {
                tab_id: t.tab_id.clone(),
                agent,
                granted,
                read_only: false,
            }
        })
        .collect()
}

/// 清单行的 fg 后缀:命中白名单 → ` fg=kimi-code(pid=9200,granted)`;
/// 未命中 → 空串(缺席即「非 AI CLI」,行更短)。
pub fn fg_suffix(row: &RosterRow) -> String {
    match &row.agent {
        Some(a) => format!(
            " fg={}(pid={},{})",
            a.agent_id,
            a.pid,
            if row.read_only {
                "read_only"
            } else if row.granted {
                "granted"
            } else {
                "ungranted"
            }
        ),
        None => String::new(),
    }
}

/// IO 薄壳:全量进程快照(一次调用,N 个 tab 共享),委托
/// running::process_snapshot(unix = ps 子进程;windows = sysinfo
/// 只刷 process;其余非 unix = 空)。失败 → 空 Vec,不猜。
pub fn ps_snapshot() -> Vec<ProcRow> {
    crate::agents::running::process_snapshot()
}

/// IO 薄壳(unix):逐 tab 取前台进程组(dup fd 上 tcgetpgrp,与
/// terminal_write 校验链同一数据源,见 writer_store.rs FgDetectFd)。
/// tab 无句柄 → None。
#[cfg(unix)]
pub fn foreground_pgids(writers: &TerminalWriterStore, tab_ids: &[String]) -> Vec<Option<i32>> {
    tab_ids
        .iter()
        .map(|id| {
            writers
                .handles(id)
                .and_then(|(_, _, fd)| crate::agents::instance::foreground_anchor_pid_for_fd(&fd))
        })
        .collect()
}

/// IO 薄壳(非 unix,2026-08-26 Windows 前台识别):ConPTY 无
/// tcgetpgrp,逐 tab 从 writer store 句柄取会话 shell 子进程 pid
/// (map 到 i32)作**子树根** —— 语义与 unix 的前台 pgid 不同
/// (unix=此刻的前台进程组;windows=该 tab 会话 shell 的进程树根,
/// 配合 build_rows_for(subtree=true) 向下匹配)。pid 缺失 → None,
/// 识别链 fail-closed。
#[cfg(not(unix))]
pub fn foreground_pgids(writers: &TerminalWriterStore, tab_ids: &[String]) -> Vec<Option<i32>> {
    tab_ids
        .iter()
        .map(|id| {
            writers
                .handles(id)
                .and_then(|(_, _, fd)| fd.shell_pid().map(|p| p as i32))
        })
        .collect()
}

/// 会话自身的 shell PID,不把启动 Kaya 的外层 Agent 当作 PTY 的前台进程。
pub fn foreground_shell_pids(
    writers: &TerminalWriterStore,
    tab_ids: &[String],
) -> Vec<Option<i32>> {
    tab_ids
        .iter()
        .map(|id| {
            writers
                .handles(id)
                .and_then(|(_, _, fd)| fd.shell_pid().map(|p| p as i32))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::catalog::load_catalog_from;
    use crate::agents::running::{parse_ps_table, proc_row_windows};
    use crate::llm::control_grants::{grant, new_control_grant_store};

    // 与 running.rs 测试同一形态:列间是真实 ps 的右对齐填充空格。
    // 9200 行命中 kimi-code 的 detect.command("kimi",token 取 basename)。
    const PS_SAMPLE: &str = "\
  501     1 /sbin/launchd
 8151   999 zsh
 9200  8151 node /Users/x/.nvm/bin/kimi
";

    fn catalog() -> Catalog {
        load_catalog_from(None)
    }

    #[test]
    fn build_rows_marks_agent_and_grant() {
        let grants = new_control_grant_store();
        grant(&grants, "tab-kimi", "kimi-code".to_string(), 9200);
        let inputs = vec![
            TabInput {
                tab_id: "tab-kimi".into(),
                pgid: Some(9200),
                shell_pid: Some(8151),
            },
            TabInput {
                tab_id: "tab-zsh".into(),
                pgid: Some(8151),
                shell_pid: Some(8151),
            },
            TabInput {
                tab_id: "tab-dead".into(),
                pgid: None,
                shell_pid: None,
            },
        ];
        let rows = build_rows(&inputs, &parse_ps_table(PS_SAMPLE), &grants, &catalog());
        assert_eq!(rows[0].agent.as_ref().unwrap().agent_id, "kimi-code");
        assert_eq!(rows[0].agent.as_ref().unwrap().pid, 9200);
        assert!(rows[0].granted);
        assert!(rows[1].agent.is_none(), "zsh 不是 collaborative CLI");
        assert!(!rows[1].granted);
        assert!(rows[2].agent.is_none(), "无 pgid(tab 无 writer 句柄)不猜");
    }

    #[test]
    fn grant_fails_when_pid_changed() {
        // control_grants 语义:授权绑定 (tab, agent, pid),pid 变 = 失效
        let grants = new_control_grant_store();
        grant(&grants, "tab-kimi", "kimi-code".to_string(), 1111);
        let inputs = vec![TabInput {
            tab_id: "tab-kimi".into(),
            pgid: Some(9200),
            shell_pid: Some(8151),
        }];
        let rows = build_rows(&inputs, &parse_ps_table(PS_SAMPLE), &grants, &catalog());
        assert!(rows[0].agent.is_some());
        assert!(
            !rows[0].granted,
            "pid 变化 = 授权失效,花名册必须如实标未授权"
        );
    }

    #[test]
    fn fg_suffix_renders_grant_state() {
        let mk = |granted, read_only| RosterRow {
            tab_id: "t1".into(),
            agent: Some(RunningAgent {
                agent_id: "kimi-code".into(),
                pid: 9200,
            }),
            granted,
            read_only,
        };
        assert_eq!(
            fg_suffix(&mk(true, false)),
            " fg=kimi-code(pid=9200,granted)"
        );
        assert_eq!(
            fg_suffix(&mk(false, false)),
            " fg=kimi-code(pid=9200,ungranted)"
        );
        assert_eq!(
            fg_suffix(&mk(true, true)),
            " fg=kimi-code(pid=9200,read_only)",
            "read-only 实例即使误传 granted=true 也绝不能显示 granted"
        );
        let no_agent = RosterRow {
            tab_id: "t2".into(),
            agent: None,
            granted: false,
            read_only: false,
        };
        assert_eq!(fg_suffix(&no_agent), "", "非白名单前台不追加 fg 段");
    }

    /// subtree=true(Windows 形态,2026-08-26):pgid 字段承载会话
    /// shell 子树根 pid,向下 BFS 匹配;授权判定与祖先链形态一致。
    #[test]
    fn build_rows_subtree_matches_windows_shape() {
        let ps_rows = vec![
            proc_row_windows(100, 4, r"C:\pwsh\pwsh.exe", &[r"C:\pwsh\pwsh.exe".into()]),
            proc_row_windows(
                200,
                100,
                r"C:\node\node.exe",
                &[
                    r"C:\node\node.exe".into(),
                    r"C:\Users\x\.nvm\bin\kimi".into(),
                ],
            ),
        ];
        let grants = new_control_grant_store();
        grant(&grants, "tab-win", "kimi-code".to_string(), 200);
        let inputs = vec![
            TabInput {
                tab_id: "tab-win".into(),
                pgid: Some(100), // 子树根 = 会话 shell pid
                shell_pid: Some(100),
            },
            TabInput {
                tab_id: "tab-nopid".into(),
                pgid: None,
                shell_pid: None,
            },
        ];
        let rows = build_rows_for(true, &inputs, &ps_rows, &grants, &catalog());
        assert_eq!(rows[0].agent.as_ref().unwrap().agent_id, "kimi-code");
        assert_eq!(rows[0].agent.as_ref().unwrap().pid, 200);
        assert!(rows[0].granted);
        assert!(rows[1].agent.is_none(), "无子树根 pid 不猜");
        // 对照:同一输入走祖先链语义(subtree=false)不命中——
        // pwsh 的祖先链(ppid=4)在快照外。
        let rows_anc = build_rows_for(false, &inputs, &ps_rows, &grants, &catalog());
        assert!(rows_anc[0].agent.is_none(), "祖先链语义下不命中子树");
    }
}
