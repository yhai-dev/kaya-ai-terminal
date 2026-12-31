//! isolated-test: 仅保存 watcher 真实采样的无 agent 候选，不授予产品权威。
use crate::pty_tauri::PtyObservationIdentity;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

const LIMIT: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ProcessIdentity {
    pub pid: i32,
    pub started_at: u64,
}

pub(crate) fn parse_uint(value: &str) -> Option<u64> {
    if value.is_empty()
        || (value.len() > 1 && value.starts_with('0'))
        || !value.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    value.parse().ok()
}
pub(crate) fn parse_process(value: &str) -> Option<ProcessIdentity> {
    let (pid, started_at) = value.split_once(':')?;
    let pid = i32::try_from(parse_uint(pid)?).ok()?;
    let started_at = parse_uint(started_at)?;
    (pid > 0 && started_at > 0).then_some(ProcessIdentity { pid, started_at })
}

pub(crate) struct ScanRow {
    pub pane: String,
    pub agent_present: bool,
    pub foreground_known: bool,
    // 此值在实际 grid 捕获前后均由 writer store 核验。
    pub captured_writer: Option<String>,
    pub process_before: Option<ProcessIdentity>,
    pub process_after: Option<ProcessIdentity>,
    pub grid_alive: Option<Arc<AtomicBool>>,
    pub pty: Option<PtyObservationIdentity>,
}
#[derive(Clone)]
pub(crate) struct Candidate {
    pub scan_seq: u64,
    pub source_revision: u64,
    pub pty: PtyObservationIdentity,
    pub process: ProcessIdentity,
    grid_alive: Arc<AtomicBool>,
}
impl Candidate {
    /// 仅验证已完成的 feed 采样覆盖本扫描；历史连续性另验。
    pub fn sampled_current_source(
        &self,
        current_source: u64,
        sampled_source: Option<u64>,
        gap_pending: bool,
        pending_edges: bool,
        frame_gap: bool,
        initialized: bool,
    ) -> bool {
        current_source >= self.source_revision
            && sampled_source == Some(current_source)
            && !gap_pending
            && !pending_edges
            && !frame_gap
            && initialized
    }
    /// 查询时由实际 writer store 复核原 grid，不能只比较 session 字符串。
    pub fn current_grid_writer(
        &self,
        read: impl FnOnce(&Arc<AtomicBool>) -> Option<String>,
    ) -> bool {
        self.grid_alive.load(Ordering::SeqCst)
            && read(&self.grid_alive).as_deref() == Some(self.pty.writer_registration.as_str())
            && self.grid_alive.load(Ordering::SeqCst)
    }
}
#[derive(Clone)]
pub(crate) struct ProjectionRow {
    pub agent: String,
    pub pty: Option<PtyObservationIdentity>,
    pub anchored: bool,
}
pub(crate) fn classify_projection(
    rows: &[ProjectionRow],
    agent: &str,
    pty: &PtyObservationIdentity,
) -> Option<bool> {
    match rows {
        [] => Some(false),
        [row] if row.anchored && row.agent == agent && row.pty.as_ref() == Some(pty) => Some(true),
        _ => None,
    }
}

#[derive(Default)]
pub(crate) struct Tracker {
    last_scan: Option<u64>,
    rows: HashMap<String, Candidate>,
    epoch: Option<String>,
    invalid_history: bool,
    history: VecDeque<(u64, bool)>,
}
impl Tracker {
    /// 实际发布帧，采样 unchanged 不产生新帧/新编号。
    pub fn record_frame(&mut self, epoch: &str, revision: u64, gap: bool, initialized: bool) {
        if epoch.is_empty() || self.epoch.as_deref().is_some_and(|e| e != epoch) {
            self.invalid_history = true;
            return;
        }
        if self
            .history
            .back()
            .is_some_and(|(r, _)| r.checked_add(1) != Some(revision))
        {
            self.invalid_history = true;
            return;
        }
        if self.epoch.is_none() {
            self.epoch = Some(epoch.to_owned());
        }
        if self.history.len() == 64 {
            self.history.pop_front();
        }
        self.history.push_back((revision, !gap && initialized));
    }
    pub fn continuous(&self, epoch: &str, baseline: u64, current: u64) -> bool {
        if self.invalid_history
            || self.epoch.as_deref() != Some(epoch)
            || baseline > current
            || self.history.back().map(|x| x.0) != Some(current)
        {
            return false;
        }
        let Some(start) = self.history.iter().position(|x| x.0 == baseline) else {
            return false;
        };
        self.history.iter().skip(start).all(|x| x.1)
    }
    /// 全量替换：缺失、重复、不确定、快档及超限均不能沿用上轮候选。
    pub fn replace(&mut self, scan_seq: u64, slow: bool, source_revision: u64, rows: Vec<ScanRow>) {
        self.rows.clear();
        if self.last_scan.is_some_and(|last| scan_seq <= last) {
            return;
        }
        self.last_scan = Some(scan_seq);
        if !slow || source_revision == 0 || rows.len() > LIMIT {
            return;
        }
        let mut seen = HashSet::new();
        let mut duplicates = HashSet::new();
        for row in &rows {
            if !seen.insert(row.pane.clone()) {
                duplicates.insert(row.pane.clone());
            }
        }
        for row in rows {
            if row.pane.is_empty()
                || duplicates.contains(&row.pane)
                || row.agent_present
                || !row.foreground_known
            {
                continue;
            }
            let (Some(writer), Some(grid), Some(pty)) =
                (row.captured_writer, row.grid_alive, row.pty)
            else {
                continue;
            };
            let Some(process) = row.process_before else {
                continue;
            };
            if process.pid <= 0 || process.started_at == 0 || row.process_after != Some(process) {
                continue;
            }
            if writer.is_empty()
                || pty.session_id.is_empty()
                || writer != pty.writer_registration
                || !grid.load(Ordering::SeqCst)
            {
                continue;
            }
            self.rows.insert(
                row.pane,
                Candidate {
                    scan_seq,
                    source_revision,
                    pty,
                    process,
                    grid_alive: grid,
                },
            );
        }
    }
    pub fn clear(&mut self) {
        self.rows.clear();
    }
    /// 只判断原始扫描与真实身份；feed 连续性/采样完成必须由上层另行核验。
    pub fn after(&self, pane: &str, pty: &PtyObservationIdentity, fence: u64) -> Option<Candidate> {
        let c = self.rows.get(pane)?;
        (c.scan_seq > fence && c.pty == *pty && c.grid_alive.load(Ordering::SeqCst))
            .then(|| c.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn pty() -> PtyObservationIdentity {
        PtyObservationIdentity {
            session_id: "session".into(),
            writer_registration: "writer".into(),
        }
    }
    fn process() -> ProcessIdentity {
        ProcessIdentity {
            pid: 101,
            started_at: 22,
        }
    }
    fn row() -> ScanRow {
        ScanRow {
            pane: "pane".into(),
            agent_present: false,
            foreground_known: true,
            captured_writer: Some("writer".into()),
            process_before: Some(process()),
            process_after: Some(process()),
            grid_alive: Some(Arc::new(AtomicBool::new(true))),
            pty: Some(pty()),
        }
    }
    #[test]
    fn raw_scan_requires_one_same_nonzero_process_after_fence() {
        let mut t = Tracker::default();
        t.replace(32, true, 7, vec![row()]);
        assert!(t.after("pane", &pty(), 31).is_some());
        assert!(t.after("pane", &pty(), 32).is_none());
        let mut changed = row();
        changed.process_after = Some(ProcessIdentity {
            pid: 102,
            started_at: 22,
        });
        t.replace(33, true, 8, vec![changed]);
        assert!(t.after("pane", &pty(), 31).is_none());
        t.replace(34, true, 9, vec![row(), row()]);
        assert!(t.after("pane", &pty(), 31).is_none());
        t.replace(35, true, 10, vec![]);
        assert!(t.after("pane", &pty(), 31).is_none());
    }
    #[test]
    fn history_rejects_gap_missing_revision_and_evicted_baseline() {
        let mut t = Tracker::default();
        t.record_frame("e", 1, false, true);
        t.record_frame("e", 2, true, true);
        t.record_frame("e", 3, false, true);
        assert!(!t.continuous("e", 1, 3));
        assert!(t.continuous("e", 3, 3));
        for i in 4..=70 {
            t.record_frame("e", i, false, true);
        }
        assert!(!t.continuous("e", 3, 70));
        assert!(t.continuous("e", 70, 70));
        t.record_frame("e", 72, false, true);
        assert!(!t.continuous("e", 70, 72));
    }
    #[test]
    fn projection_requires_exact_anchor_and_reports_real_present() {
        let target = pty();
        let row = ProjectionRow {
            agent: "codex".into(),
            pty: Some(target.clone()),
            anchored: true,
        };
        assert_eq!(classify_projection(&[], "codex", &target), Some(false));
        assert_eq!(
            classify_projection(&[row.clone()], "codex", &target),
            Some(true)
        );
        assert_eq!(
            classify_projection(
                &[ProjectionRow {
                    anchored: false,
                    ..row.clone()
                }],
                "codex",
                &target
            ),
            None
        );
        assert_eq!(
            classify_projection(&[row.clone(), row], "codex", &target),
            None
        );
    }
    #[test]
    fn source_completion_watermark_cannot_be_invented() {
        let mut t = Tracker::default();
        t.replace(32, true, 7, vec![row()]);
        let c = t.after("pane", &pty(), 31).unwrap();
        assert!(!c.sampled_current_source(7, None, false, false, false, true));
        assert!(!c.sampled_current_source(8, Some(7), false, false, false, true));
        assert!(!c.sampled_current_source(8, Some(8), true, false, false, true));
        assert!(c.sampled_current_source(8, Some(8), false, false, false, true));
    }
}
