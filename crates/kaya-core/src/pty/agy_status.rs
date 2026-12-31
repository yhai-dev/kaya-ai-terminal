//! OSC 7501 只读状态。封闭枚举是唯一能离开解析器的报文内容。

use crate::agents::instance::InstanceIdentity;
#[cfg(unix)]
use crate::agents::{catalog::Catalog, detect::AgyBinaryStamp};
#[cfg(unix)]
use kaya_agent_observer::native::NativeProcessIdentity;
#[cfg(unix)]
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PREFIX: &[u8] = b"\x1b]7501;";
pub const TERMINAL_REPLY: &str = "\x1b]7501;?\x1b\\";
const MAX_SEQUENCE_BYTES: usize = 4096;
const QUERY_LIFETIME: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgyTurnStatus {
    Idle,
    Working,
    Waiting,
    Done,
    Error,
}

impl AgyTurnStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::Done => "done",
            Self::Error => "error",
        }
    }

    pub fn from_wire(wire: kaya_pty_protocol::AgyWireTurnStatus) -> Option<Self> {
        match wire {
            kaya_pty_protocol::AgyWireTurnStatus::Idle => Some(Self::Idle),
            kaya_pty_protocol::AgyWireTurnStatus::Working => Some(Self::Working),
            kaya_pty_protocol::AgyWireTurnStatus::Waiting => Some(Self::Waiting),
            kaya_pty_protocol::AgyWireTurnStatus::Done => Some(Self::Done),
            kaya_pty_protocol::AgyWireTurnStatus::Error => Some(Self::Error),
            kaya_pty_protocol::AgyWireTurnStatus::Unknown => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReportOrigin {
    owner: InstanceIdentity,
    captured_at: Instant,
}

#[cfg(test)]
impl ReportOrigin {
    fn sample(sample: &mut impl FnMut() -> Option<InstanceIdentity>) -> Option<Self> {
        let captured_at = Instant::now();
        let owner = sample().filter(|owner| owner.started_at != 0)?;
        Some(Self { owner, captured_at })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatusReport {
    origin: ReportOrigin,
    // clear 是有效报文，只有外层 None 表示无可信报文。
    state: Option<AgyTurnStatus>,
}

/// Reader 只采样内核进程和磁盘上的文件指纹。此证据仍需验证 CLI 签名。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgyOscCandidate {
    owner: InstanceIdentity,
    #[cfg(unix)]
    executable: Option<(NativeProcessIdentity, AgyBinaryStamp)>,
}

#[derive(Clone)]
pub struct AgyQueryOrigin {
    candidate: AgyOscCandidate,
    captured_at: Instant,
}

impl AgyQueryOrigin {
    fn sample(sample: &mut impl FnMut() -> Option<AgyOscCandidate>) -> Option<Self> {
        let captured_at = Instant::now();
        let candidate = sample().filter(|candidate| candidate.owner.started_at != 0)?;
        Some(Self {
            candidate,
            captured_at,
        })
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct AgyQueryIdentity {
    pub generation: String,
    pub query_id: String,
}

pub struct AgyQueryReceipt {
    id: u64,
    origin: AgyQueryOrigin,
    #[cfg(unix)]
    probe_lane: Arc<Mutex<()>>,
}

impl AgyQueryReceipt {
    pub fn owner(&self) -> InstanceIdentity {
        self.origin.candidate.owner
    }

    #[cfg(unix)]
    fn matches_foreground_with(
        &self,
        fd: &crate::pty::FgDetectFd,
        catalog: impl FnOnce() -> Catalog,
    ) -> bool {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        return sample_osc7501_candidate_with(fd, catalog).as_ref() == Some(&self.origin.candidate);
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (fd, catalog);
            false
        }
    }

    pub fn matches_foreground(&self, fd: &crate::pty::FgDetectFd) -> bool {
        #[cfg(unix)]
        return self.matches_foreground_with(fd, crate::agents::catalog::load_catalog);
        #[cfg(not(unix))]
        {
            let _ = fd;
            false
        }
    }

    /// 冷缓存时可能启动有界 --help，只能在 FIFO 取 lease 前的工作线程调用。
    pub fn verify_peer(&self, may_probe: impl Fn() -> bool) -> bool {
        #[cfg(unix)]
        return self.verify_peer_with(crate::agents::catalog::load_catalog, may_probe);
        #[cfg(not(unix))]
        {
            let _ = may_probe;
            false
        }
    }

    #[cfg(unix)]
    fn verify_peer_with(
        &self,
        catalog: impl FnOnce() -> Catalog,
        may_probe: impl Fn() -> bool,
    ) -> bool {
        let Some((_, executable)) = &self.origin.candidate.executable else {
            return false;
        };
        if let Some(found) = executable.cached_verdict() {
            return found;
        }
        // 确保同 session 同时至多一份冷验证。探测过程中不锁展示槽。
        let Ok(_probe) = self.probe_lane.try_lock() else {
            return false;
        };
        may_probe()
            && catalog()
                .agents
                .iter()
                .find(|entry| entry.is_antigravity_cli())
                .is_some_and(|entry| executable.verify_installed(entry, may_probe))
    }
}

/// 每条 PTY 的 reader 私有。所有完整或截断的报文都在进入屏幕、
/// scrollback 与 terminal_read 之前丢弃，探测只保留原进程身份。
#[derive(Default)]
pub struct AgyOscFilter {
    matched: usize,
    payload: Vec<u8>,
    origin: Option<AgyQueryOrigin>,
    query: Option<AgyQueryOrigin>,
    oversize: bool,
    saw_escape: bool,
}

impl AgyOscFilter {
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn strip(
        &mut self,
        chunk: &[u8],
        mut sample: impl FnMut() -> Option<InstanceIdentity>,
    ) -> (Vec<u8>, Option<StatusReport>) {
        self.strip_with_candidate(chunk, || {
            sample().map(|owner| AgyOscCandidate {
                owner,
                #[cfg(unix)]
                executable: None,
            })
        })
    }

    pub fn strip_with_candidate(
        &mut self,
        chunk: &[u8],
        mut sample: impl FnMut() -> Option<AgyOscCandidate>,
    ) -> (Vec<u8>, Option<StatusReport>) {
        self.query = None;
        let mut visible = Vec::with_capacity(chunk.len());
        let mut latest = None;
        // 同一次 read 内的多个报文共用前后采样，避免不可信输出放大 OS 查询。
        let mut before = None;
        let mut after = None;
        let mut offset = 0;
        while offset < chunk.len() {
            if self.matched == 0 {
                let tail = &chunk[offset..];
                let Some(escape) = tail.iter().position(|byte| *byte == PREFIX[0]) else {
                    visible.extend_from_slice(tail);
                    break;
                };
                visible.extend_from_slice(&tail[..escape]);
                offset += escape;
                let available = (chunk.len() - offset).min(PREFIX.len());
                if chunk[offset..offset + available] != PREFIX[..available] {
                    visible.push(PREFIX[0]);
                    offset += 1;
                    continue;
                }
                self.origin = before
                    .get_or_insert_with(|| AgyQueryOrigin::sample(&mut sample))
                    .clone();
                self.matched = available;
                offset += available;
                continue;
            }
            let byte = chunk[offset];
            if self.matched < PREFIX.len() {
                if byte == PREFIX[self.matched] {
                    self.matched += 1;
                    offset += 1;
                } else {
                    visible.extend_from_slice(&PREFIX[..self.matched]);
                    self.reset();
                }
                continue;
            }
            if self.saw_escape && byte != b'\\' {
                // 一个新的 ESC 序列中断了截断报文。丢掉旧 payload，并重新
                // 识别新的控制序列，不吞下一轮的正常 TUI 输出。
                self.reset();
                self.matched = 1;
                self.origin = before
                    .get_or_insert_with(|| AgyQueryOrigin::sample(&mut sample))
                    .clone();
                continue;
            }
            offset += 1;
            if self.saw_escape || byte == b'\x07' {
                let terminator_len = 1 + usize::from(self.saw_escape);
                if !self.oversize
                    && PREFIX.len() + self.payload.len() + terminator_len <= MAX_SEQUENCE_BYTES
                {
                    if let Some(source) = self.origin.take() {
                        if after.get_or_insert_with(&mut sample).as_ref() == Some(&source.candidate)
                        {
                            if self.payload == b"?" {
                                self.query = Some(source);
                            } else if let Some(state) = parse_root_state(&self.payload) {
                                let origin = ReportOrigin {
                                    owner: source.candidate.owner,
                                    captured_at: source.captured_at,
                                };
                                latest = Some(StatusReport { origin, state });
                            }
                        }
                    }
                }
                self.reset();
            } else if byte == PREFIX[0] {
                self.saw_escape = true;
            } else if matches!(byte, 0x18 | 0x1a) {
                self.reset();
            } else if self.payload.len() < MAX_SEQUENCE_BYTES - PREFIX.len() - 1 {
                self.payload.push(byte);
            } else {
                self.oversize = true;
            }
        }
        (visible, latest)
    }

    pub fn take_query(&mut self) -> Option<AgyQueryOrigin> {
        self.query.take()
    }

    fn reset(&mut self) {
        self.matched = 0;
        self.payload.clear();
        self.origin = None;
        self.oversize = false;
        self.saw_escape = false;
    }
}

fn parse_root_state(payload: &[u8]) -> Option<Option<AgyTurnStatus>> {
    let mut value = None;
    for pair in payload.split(|byte| *byte == b':') {
        let Some(separator) = pair.iter().position(|byte| *byte == b'=') else {
            continue;
        };
        match pair[..separator].trim_ascii() {
            b"id" => return None, // 只展示 CLI 根状态，子任务不能覆盖。
            b"state" => value = Some(pair[separator + 1..].trim_ascii()),
            _ => {}
        }
    }
    Some(match value? {
        b"idle" => Some(AgyTurnStatus::Idle),
        b"working" => Some(AgyTurnStatus::Working),
        b"blocked" => Some(AgyTurnStatus::Waiting),
        b"done" => Some(AgyTurnStatus::Done),
        b"error" => Some(AgyTurnStatus::Error),
        b"clear" => None,
        _ => return None,
    })
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn walk_symlink_chain(
    start: &std::path::Path,
) -> Option<(std::path::PathBuf, Vec<std::path::PathBuf>)> {
    use std::collections::HashSet;

    if !start.is_absolute() || start.file_name().is_none() {
        return None;
    }
    let mut chain = Vec::with_capacity(9);
    let mut visited = HashSet::new();
    let mut current = start.to_path_buf();
    for hop in 0..=8 {
        if !visited.insert(current.clone()) {
            return None;
        }
        chain.push(current.clone());
        match std::fs::read_link(&current) {
            Ok(target) => {
                if hop == 8 {
                    return None;
                }
                current = if target.is_absolute() {
                    target
                } else {
                    current.parent()?.join(target)
                };
                if !current.is_absolute() || current.file_name().is_none() {
                    return None;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::InvalidInput => {
                return Some((current, chain));
            }
            Err(_) => return None,
        }
    }
    None
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn append_verified_symlink_chain(
    name_paths: &mut Vec<std::path::PathBuf>,
    candidate: &std::path::Path,
    expected_canonical: &std::path::Path,
) {
    if let Some((final_path, chain)) = walk_symlink_chain(candidate) {
        if final_path.canonicalize().ok().as_deref() == Some(expected_canonical) {
            name_paths.extend(chain);
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn sample_osc7501_candidate_with(
    fd: &crate::pty::FgDetectFd,
    catalog: impl FnOnce() -> Catalog,
) -> Option<AgyOscCandidate> {
    use crate::agents::instance::foreground_instance_for_fd;
    use crate::agents::running::{antigravity_interactive_args, is_agy_command_name};
    use kaya_agent_observer::native::{
        command_arguments, process_exec_path, process_executable, sample_process, ProcessExecutable,
    };
    use std::path::Path;

    let before = foreground_instance_for_fd(fd)?;
    if before.started_at == 0 {
        return None;
    }
    let native = sample_process(u32::try_from(before.pid).ok()?)?.identity;
    let args = command_arguments(native)?;
    if !antigravity_interactive_args(args.get(1..)?) {
        return None;
    }
    let exec_kind = process_executable(native)?;
    let (stamp, name_paths) = match &exec_kind {
        ProcessExecutable::Live(live_path) => {
            let stamp = AgyBinaryStamp::read(live_path)?;
            let mut name_paths = vec![live_path.clone()];
            if let Some(exec_path) = process_exec_path(native) {
                append_verified_symlink_chain(&mut name_paths, &exec_path, stamp.path());
            }
            if let Some(arg0) = args.first() {
                append_verified_symlink_chain(&mut name_paths, Path::new(arg0), stamp.path());
            }
            (stamp, name_paths)
        }
        ProcessExecutable::UnlinkedExecPath(exec_path) => {
            let (target_path, name_paths) = walk_symlink_chain(exec_path)?;
            let stamp = AgyBinaryStamp::read(&target_path)?;
            (stamp, name_paths)
        }
    };

    let accepted_name = stamp.cached_verdict() == Some(true)
        || name_paths.iter().any(|path| is_agy_command_name(path, &[]))
        || catalog()
            .agents
            .into_iter()
            .find(|entry| entry.is_antigravity_cli())
            .is_some_and(|entry| {
                let declared = entry.effective_commands();
                name_paths
                    .iter()
                    .any(|path| is_agy_command_name(path, &declared))
            });
    if !accepted_name {
        return None;
    }

    if process_executable(native).as_ref() != Some(&exec_kind) {
        return None;
    }
    let confirm_stamp = match &exec_kind {
        ProcessExecutable::Live(live_path) => AgyBinaryStamp::read(live_path),
        ProcessExecutable::UnlinkedExecPath(exec_path) => walk_symlink_chain(exec_path)
            .and_then(|(target_path, _)| AgyBinaryStamp::read(&target_path)),
    };
    if confirm_stamp.as_ref() != Some(&stamp) || foreground_instance_for_fd(fd)? != before {
        return None;
    }
    Some(AgyOscCandidate {
        owner: before,
        executable: Some((native, stamp)),
    })
}

#[cfg(unix)]
fn sample_osc7501_owner_with(
    fd: &crate::pty::FgDetectFd,
    catalog: impl FnOnce() -> Catalog,
) -> Option<InstanceIdentity> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let candidate = sample_osc7501_candidate_with(fd, catalog)?;
        let (_, executable) = candidate.executable?;
        (executable.cached_verdict() == Some(true)).then_some(candidate.owner)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (fd, catalog);
        None
    }
}

/// 候选必须是当前 PTY 内核确认的前台可执行文件和交互调用。
/// 此处没有探测子进程，在 reader 和最终 writer 锁内都可复用。
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn sample_osc7501_candidate(fd: &crate::pty::FgDetectFd) -> Option<AgyOscCandidate> {
    sample_osc7501_candidate_with(fd, crate::agents::catalog::load_catalog)
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
pub fn sample_osc7501_candidate(_fd: &crate::pty::FgDetectFd) -> Option<AgyOscCandidate> {
    None
}

/// Watcher 已验证这个实例时，只读复核同时命中原有 CLI 签名缓存。
#[cfg(unix)]
pub fn sample_osc7501_owner(fd: &crate::pty::FgDetectFd) -> Option<InstanceIdentity> {
    sample_osc7501_owner_with(fd, crate::agents::catalog::load_catalog)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgyDisplayStatus {
    pub owner: Option<InstanceIdentity>,
    pub revision: u64,
    pub state: Option<AgyTurnStatus>,
}

/// 每条 PTY 有一槽。reader 给候选，watcher 核对当前交互实例后发布。
/// 该展示状态不进入屏幕、等待、审计和协同状态机。
#[derive(Default)]
pub struct AgyDisplay {
    report: Option<StatusReport>,
    current: Option<AgyDisplayStatus>,
    invalidated_at: Option<Instant>,
    next_query: u64,
    pending_query: Option<AgyQueryReceipt>,
    #[cfg(unix)]
    probe_lane: Arc<Mutex<()>>,
}

impl AgyDisplay {
    pub fn record(&mut self, report: StatusReport) {
        if self
            .invalidated_at
            .is_none_or(|at| report.origin.captured_at > at)
        {
            self.report = Some(report);
        }
    }

    /// 接入独立 PTY 宿主转发的 OSC 7501 状态，锚定 `Instant::now() - age_ms` 防止陈旧报文绕过 `invalidated_at`。
    pub fn record_hosted_status(&mut self, wire: &kaya_pty_protocol::AgyWireStatus) -> bool {
        const MAX_HOSTED_AGE_MS: u64 = 365 * 86_400_000;
        if wire.owner_pid <= 0 || wire.owner_started_at == 0 || wire.age_ms > MAX_HOSTED_AGE_MS {
            return false;
        }
        let state = match wire.status {
            None => None,
            Some(w) => match AgyTurnStatus::from_wire(w) {
                Some(s) => Some(s),
                None => return false,
            },
        };
        let Some(captured_at) = Instant::now().checked_sub(Duration::from_millis(wire.age_ms))
        else {
            return false;
        };
        if self.invalidated_at.is_some_and(|at| captured_at <= at) {
            return false;
        }
        let report = StatusReport {
            origin: ReportOrigin {
                owner: InstanceIdentity {
                    pid: wire.owner_pid,
                    started_at: wire.owner_started_at,
                },
                captured_at,
            },
            state,
        };
        self.record(report);
        true
    }

    #[cfg(unix)]
    fn register_hosted_query_with(
        &mut self,
        wire: &kaya_pty_protocol::AgyWireQuery,
        fg_fd: &crate::pty::FgDetectFd,
        catalog: impl FnOnce() -> Catalog,
    ) -> Option<AgyQueryIdentity> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            if wire.candidate_pid <= 0
                || wire.candidate_started_at == 0
                || wire.age_ms >= QUERY_LIFETIME.as_millis() as u64
            {
                return None;
            }
            let captured_at = Instant::now().checked_sub(Duration::from_millis(wire.age_ms))?;
            let candidate = sample_osc7501_candidate_with(fg_fd, catalog)?;
            let expected = InstanceIdentity {
                pid: wire.candidate_pid,
                started_at: wire.candidate_started_at,
            };
            if candidate.owner != expected {
                return None;
            }
            self.register_query(AgyQueryOrigin {
                candidate,
                captured_at,
            })
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (wire, fg_fd, catalog);
            None
        }
    }

    /// 接入独立 PTY 宿主转发的 OSC 7501 `?` 探测，须在当前前台 PTY fd 复核进程与二进制身份。
    pub fn register_hosted_query(
        &mut self,
        wire: &kaya_pty_protocol::AgyWireQuery,
        fg_fd: &crate::pty::FgDetectFd,
    ) -> Option<AgyQueryIdentity> {
        #[cfg(unix)]
        {
            self.register_hosted_query_with(wire, fg_fd, crate::agents::catalog::load_catalog)
        }
        #[cfg(not(unix))]
        {
            let _ = (wire, fg_fd);
            None
        }
    }

    pub fn current(&self) -> Option<AgyDisplayStatus> {
        self.current
    }

    pub fn register_query(&mut self, source: AgyQueryOrigin) -> Option<AgyQueryIdentity> {
        let id = self.next_query.checked_add(1)?;
        let query = AgyQueryReceipt {
            id,
            origin: source,
            #[cfg(unix)]
            probe_lane: self.probe_lane.clone(),
        };
        if !self.query_is_current(&query) {
            return None;
        }
        self.next_query = id;
        let generation = query.owner().generation();
        self.pending_query = Some(query);
        Some(AgyQueryIdentity {
            generation,
            query_id: id.to_string(),
        })
    }

    pub fn claim_query(&mut self, identity: &AgyQueryIdentity) -> Option<AgyQueryReceipt> {
        let query = self.pending_query.as_ref()?;
        if query.id.to_string() != identity.query_id
            || query.owner().generation() != identity.generation
            || !self.query_is_current(query)
        {
            return None;
        }
        self.pending_query.take()
    }

    pub fn query_is_current(&self, query: &AgyQueryReceipt) -> bool {
        query.origin.captured_at.elapsed() < QUERY_LIFETIME
            && self
                .invalidated_at
                .is_none_or(|at| query.origin.captured_at > at)
    }

    pub fn reconcile(&mut self, owner: Option<InstanceIdentity>) -> Option<AgyDisplayStatus> {
        // 旧实例进入壳或身份不明后，旧报文即使再次遇到相同 PID
        // 也不能重新成为显示状态。reader 和 watcher 均单飞。
        self.report = self
            .report
            .filter(|report| Some(report.origin.owner) == owner);
        let state = self.report.and_then(|report| report.state);
        if self.current.map_or(owner.is_none(), |previous| {
            previous.owner == owner && previous.state == state
        }) {
            return None;
        }
        // 迟到的 reader 候选即使之后再次匹配同一进程，也必须晚于上次撤销。
        if self
            .current
            .is_some_and(|previous| previous.owner.is_some() && previous.owner != owner)
        {
            self.invalidated_at = Some(Instant::now());
        }
        let revision = self.current.map_or(1, |previous| previous.revision + 1);
        let current = AgyDisplayStatus {
            owner,
            revision,
            state,
        };
        self.current = Some(current);
        Some(current)
    }
}

#[cfg(test)]
#[path = "agy_status_hosted_test.rs"]
mod hosted_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(started_at: u64) -> InstanceIdentity {
        InstanceIdentity {
            pid: 42,
            started_at,
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn osc_owner_rejects_an_unverified_same_name_foreground_executable() {
        use kaya_agent_observer::native::{executable_path, sample_process};
        use portable_pty::{native_pty_system, CommandBuilder, PtySize};

        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("agy");
        let source = directory.path().join("fixture.c");
        std::fs::write(
            &source,
            "#include <stdio.h>\nint main(void) { return getchar() == EOF; }\n",
        )
        .unwrap();
        assert!(std::process::Command::new("cc")
            .arg(&source)
            .arg("-o")
            .arg(&executable)
            .status()
            .unwrap()
            .success());
        let pair = native_pty_system().openpty(PtySize::default()).unwrap();
        let fd = crate::pty::writer_store::dup_master_fd(pair.master.as_ref()).unwrap();
        let mut child = pair
            .slave
            .spawn_command(CommandBuilder::new(&executable))
            .unwrap();
        let pid = child.process_id().unwrap();
        let expected_path = executable.canonicalize().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let ready = loop {
            let path = sample_process(pid)
                .and_then(|process| executable_path(process.identity))
                .and_then(|path| path.canonicalize().ok());
            if path.as_ref() == Some(&expected_path) {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let foreground = crate::agents::instance::foreground_instance_for_fd(&fd);
        let sampled = sample_osc7501_owner(&fd);
        child.kill().unwrap();
        child.wait().unwrap();

        assert!(ready, "kernel reports the native fixture executable");
        assert_eq!(foreground.unwrap().pid, pid as i32);
        assert_eq!(sampled, None);
    }

    #[cfg(target_os = "macos")]
    pub(super) fn compile_agy_fixture(path: &std::path::Path, valid_help: bool) {
        use std::os::unix::fs::PermissionsExt;

        let source = path.with_extension("c");
        let help_stmt = if valid_help {
            r#"if (argc > 1 && strcmp(argv[1], "--help") == 0) {
        printf("  --conversation   Resume by ID\n  acp   Start the Agent Client Protocol (ACP) stdio server\n");
        return 0;
    }"#
        } else {
            r#"if (argc > 1 && strcmp(argv[1], "--help") == 0) {
        printf("unrelated cli\n");
        return 0;
    }"#
        };
        std::fs::write(
            &source,
            format!(
                "#include <stdio.h>\n#include <string.h>\nint main(int argc, char **argv) {{\n    {help_stmt}\n    puts(\"READY\");\n    fflush(stdout);\n    return getchar() == EOF;\n}}\n"
            ),
        )
        .unwrap();
        assert!(std::process::Command::new("cc")
            .arg(&source)
            .arg("-o")
            .arg(path)
            .status()
            .unwrap()
            .success());
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(target_os = "macos")]
    pub(super) fn wait_for_fixture_ready(master: &dyn portable_pty::MasterPty) {
        use std::io::{BufRead, BufReader};

        let mut line = String::new();
        BufReader::new(master.try_clone_reader().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line.trim(), "READY");
    }

    #[cfg(target_os = "macos")]
    pub(super) fn wait_for_pty_executable(pid: u32, expected_canonical: &std::path::Path) {
        use kaya_agent_observer::native::{executable_path, sample_process};

        let deadline = Instant::now() + Duration::from_secs(2);
        let ready = loop {
            let path = sample_process(pid)
                .and_then(|process| executable_path(process.identity))
                .and_then(|path| path.canonicalize().ok());
            if path.as_ref() == Some(&expected_canonical.to_path_buf()) {
                break true;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for executable path {}",
                expected_canonical.display()
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(ready);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn osc_candidate_and_owner_survive_unlinked_in_place_replacement_and_fail_closed_on_deletion() {
        use kaya_agent_observer::native::{
            executable_path, process_executable, sample_process, ProcessExecutable,
        };
        use portable_pty::{native_pty_system, CommandBuilder, PtySize};
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let v1 = directory.path().join("agy-v1");
        let v2 = directory.path().join("agy-v2");
        compile_agy_fixture(&v1, true);
        compile_agy_fixture(&v2, true);

        let exe_link = directory.path().join("agy.exe");
        let cli_link = directory.path().join("agy");
        symlink(&v1, &exe_link).unwrap();
        symlink(&exe_link, &cli_link).unwrap();

        let mut catalog = crate::agents::catalog::load_catalog_from(None);
        catalog
            .agents
            .iter_mut()
            .find(|entry| entry.is_antigravity_cli())
            .unwrap()
            .detect
            .command = cli_link.to_string_lossy().into_owned();

        let pair = native_pty_system().openpty(PtySize::default()).unwrap();
        let fd = crate::pty::writer_store::dup_master_fd(pair.master.as_ref()).unwrap();
        let mut cmd = CommandBuilder::new(&cli_link);
        cmd.arg("--conversation");
        cmd.arg("conv-1");
        let mut child = pair.slave.spawn_command(cmd).unwrap();
        drop(pair.slave);
        let pid = child.process_id().unwrap();
        wait_for_fixture_ready(pair.master.as_ref());
        wait_for_pty_executable(pid, &v1.canonicalize().unwrap());

        let expected_owner = crate::agents::instance::foreground_instance_for_fd(&fd).unwrap();
        let native = sample_process(pid).unwrap().identity;

        // 模拟 npm / 安装器原位升级：切换链接到 v2 并删除旧二进制 v1。
        let temp_link = directory.path().join("agy.exe.new");
        symlink(&v2, &temp_link).unwrap();
        std::fs::rename(&temp_link, &exe_link).unwrap();
        std::fs::remove_file(&v1).unwrap();

        assert_eq!(executable_path(native), None);
        assert!(matches!(
            process_executable(native),
            Some(ProcessExecutable::UnlinkedExecPath(_))
        ));

        let candidate = sample_osc7501_candidate_with(&fd, || catalog.clone());
        assert!(
            candidate.is_some(),
            "unlinked AGY process with replaced symlink target should remain an OSC candidate"
        );

        let mut filter = AgyOscFilter::default();
        let mut display = AgyDisplay::default();
        let _ = filter.strip_with_candidate(TERMINAL_REPLY.as_bytes(), || {
            sample_osc7501_candidate_with(&fd, || catalog.clone())
        });
        let query = display
            .register_query(filter.take_query().unwrap())
            .unwrap();
        let receipt = display.claim_query(&query).unwrap();

        assert!(receipt.verify_peer_with(|| catalog.clone(), || true));
        assert!(receipt.matches_foreground_with(&fd, || catalog.clone()));
        assert_eq!(
            sample_osc7501_owner_with(&fd, || catalog.clone()),
            Some(expected_owner)
        );

        // 删除新目标后必须 fail-closed，不再认为可归属。
        std::fs::remove_file(&v2).unwrap();
        assert_eq!(sample_osc7501_candidate_with(&fd, || catalog.clone()), None);
        assert_eq!(sample_osc7501_owner_with(&fd, || catalog.clone()), None);
        assert!(!receipt.matches_foreground_with(&fd, || catalog.clone()));

        let _ = child.kill();
        drop(fd);
        drop(pair.master);
        let _ = child.wait();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn osc_candidate_accepts_symlinked_version_target_and_declared_override_name_while_rejecting_unrelated_binary(
    ) {
        use portable_pty::{native_pty_system, CommandBuilder, PtySize};
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();

        // A) symlinked version target: dir/agy -> dir/versions/1.5.27/antigravity-bin
        let version_dir = directory.path().join("versions").join("1.5.27");
        std::fs::create_dir_all(&version_dir).unwrap();
        let versioned_bin = version_dir.join("antigravity-bin");
        compile_agy_fixture(&versioned_bin, true);
        let symlink_agy = directory.path().join("agy");
        symlink(&versioned_bin, &symlink_agy).unwrap();

        let default_catalog = || crate::agents::catalog::load_catalog_from(None);
        let mut catalog_for_symlink = crate::agents::catalog::load_catalog_from(None);
        catalog_for_symlink
            .agents
            .iter_mut()
            .find(|entry| entry.is_antigravity_cli())
            .unwrap()
            .extra_commands
            .push(symlink_agy.to_string_lossy().into_owned());

        let pair_a = native_pty_system().openpty(PtySize::default()).unwrap();
        let fd_a = crate::pty::writer_store::dup_master_fd(pair_a.master.as_ref()).unwrap();
        let mut child_a = pair_a
            .slave
            .spawn_command(CommandBuilder::new(&symlink_agy))
            .unwrap();
        drop(pair_a.slave);
        let pid_a = child_a.process_id().unwrap();
        wait_for_fixture_ready(pair_a.master.as_ref());
        wait_for_pty_executable(pid_a, &versioned_bin.canonicalize().unwrap());
        let owner_a = crate::agents::instance::foreground_instance_for_fd(&fd_a).unwrap();

        assert!(
            sample_osc7501_candidate_with(&fd_a, default_catalog).is_some(),
            "symlinked version target launched via agy must be accepted as OSC candidate"
        );
        let mut filter_a = AgyOscFilter::default();
        let mut display_a = AgyDisplay::default();
        let _ = filter_a.strip_with_candidate(TERMINAL_REPLY.as_bytes(), || {
            sample_osc7501_candidate_with(&fd_a, default_catalog)
        });
        let query_a = display_a
            .register_query(filter_a.take_query().unwrap())
            .unwrap();
        let receipt_a = display_a.claim_query(&query_a).unwrap();
        assert!(receipt_a.verify_peer_with(|| catalog_for_symlink.clone(), || true));
        assert_eq!(
            sample_osc7501_owner_with(&fd_a, || catalog_for_symlink.clone()),
            Some(owner_a)
        );
        let _ = child_a.kill();
        drop(fd_a);
        drop(pair_a.master);
        let _ = child_a.wait();

        // B) 声明过的 override 名应通过，未声明的同形态二进制在冷缓存下应被拒绝。
        let custom_agy = directory.path().join("my-agy");
        compile_agy_fixture(&custom_agy, true);
        let mut override_catalog = crate::agents::catalog::load_catalog_from(None);
        override_catalog
            .agents
            .iter_mut()
            .find(|entry| entry.is_antigravity_cli())
            .unwrap()
            .extra_commands
            .push(custom_agy.to_string_lossy().into_owned());

        let pair_b = native_pty_system().openpty(PtySize::default()).unwrap();
        let fd_b = crate::pty::writer_store::dup_master_fd(pair_b.master.as_ref()).unwrap();
        let mut child_b = pair_b
            .slave
            .spawn_command(CommandBuilder::new(&custom_agy))
            .unwrap();
        drop(pair_b.slave);
        let pid_b = child_b.process_id().unwrap();
        wait_for_fixture_ready(pair_b.master.as_ref());
        wait_for_pty_executable(pid_b, &custom_agy.canonicalize().unwrap());
        let owner_b = crate::agents::instance::foreground_instance_for_fd(&fd_b).unwrap();

        assert_eq!(sample_osc7501_candidate_with(&fd_b, default_catalog), None);
        assert_eq!(sample_osc7501_owner_with(&fd_b, default_catalog), None);

        assert!(
            sample_osc7501_candidate_with(&fd_b, || override_catalog.clone()).is_some(),
            "declared override command name must be accepted as OSC candidate"
        );
        let mut filter_b = AgyOscFilter::default();
        let mut display_b = AgyDisplay::default();
        let _ = filter_b.strip_with_candidate(TERMINAL_REPLY.as_bytes(), || {
            sample_osc7501_candidate_with(&fd_b, || override_catalog.clone())
        });
        let query_b = display_b
            .register_query(filter_b.take_query().unwrap())
            .unwrap();
        let receipt_b = display_b.claim_query(&query_b).unwrap();
        assert!(receipt_b.verify_peer_with(|| override_catalog.clone(), || true));
        assert_eq!(
            sample_osc7501_owner_with(&fd_b, || override_catalog.clone()),
            Some(owner_b)
        );
        let _ = child_b.kill();
        drop(fd_b);
        drop(pair_b.master);
        let _ = child_b.wait();

        // C) 即使命令名在 override 列表中，未通过 --help 签名验证也不得成为 owner。
        let fake_agy = directory.path().join("fake-agy");
        compile_agy_fixture(&fake_agy, false);
        let mut fake_catalog = crate::agents::catalog::load_catalog_from(None);
        fake_catalog
            .agents
            .iter_mut()
            .find(|entry| entry.is_antigravity_cli())
            .unwrap()
            .extra_commands
            .push(fake_agy.to_string_lossy().into_owned());

        let pair_c = native_pty_system().openpty(PtySize::default()).unwrap();
        let fd_c = crate::pty::writer_store::dup_master_fd(pair_c.master.as_ref()).unwrap();
        let mut child_c = pair_c
            .slave
            .spawn_command(CommandBuilder::new(&fake_agy))
            .unwrap();
        drop(pair_c.slave);
        let pid_c = child_c.process_id().unwrap();
        wait_for_fixture_ready(pair_c.master.as_ref());
        wait_for_pty_executable(pid_c, &fake_agy.canonicalize().unwrap());

        assert!(sample_osc7501_candidate_with(&fd_c, || fake_catalog.clone()).is_some());
        let mut filter_c = AgyOscFilter::default();
        let mut display_c = AgyDisplay::default();
        let _ = filter_c.strip_with_candidate(TERMINAL_REPLY.as_bytes(), || {
            sample_osc7501_candidate_with(&fd_c, || fake_catalog.clone())
        });
        let query_c = display_c
            .register_query(filter_c.take_query().unwrap())
            .unwrap();
        let receipt_c = display_c.claim_query(&query_c).unwrap();
        assert!(!receipt_c.verify_peer_with(|| fake_catalog.clone(), || true));
        assert_eq!(
            sample_osc7501_owner_with(&fd_c, || fake_catalog.clone()),
            None
        );
        let _ = child_c.kill();
        drop(fd_c);
        drop(pair_c.master);
        let _ = child_c.wait();
    }

    #[test]
    fn status_frames_split_at_every_byte_and_never_reach_terminal_output() {
        let data = b"before\x1b]7501;state=blocked:kind=auth:msg=c2Vuc2l0aXZl\x1b\\after";
        for split in 0..=data.len() {
            let mut filter = AgyOscFilter::default();
            let (mut visible, first) = filter.strip(&data[..split], || Some(owner(10)));
            let (rest, second) = filter.strip(&data[split..], || Some(owner(10)));
            visible.extend(rest);
            assert_eq!(visible, b"beforeafter");
            assert_eq!(
                first
                    .or(second)
                    .map(|report| (report.origin.owner, report.state)),
                Some((owner(10), Some(AgyTurnStatus::Waiting)))
            );
            assert!(!(first.is_some() && second.is_some()));
        }
    }

    #[test]
    fn truncated_invalid_child_and_overlong_reports_do_not_become_state_or_text() {
        let mut filter = AgyOscFilter::default();
        let mut oversized = b"\x1b]7501;state=done:msg=".to_vec();
        oversized.extend(std::iter::repeat_n(b'A', 8192));
        let (visible, status) = filter.strip(&oversized, || Some(owner(10)));
        assert!(visible.is_empty());
        assert_eq!(status, None);
        let (visible, status) = filter.strip(
            b"\x07\x1b]7501;state=working:id=child\x07\x1b]7501;state=unknown\x07\x1b]7501;msg=no-state\x07\x1b[31mnormal",
            || Some(owner(10)),
        );
        assert_eq!(visible, b"\x1b[31mnormal");
        assert_eq!(status, None);
        let (visible, status) =
            filter.strip(b"\x1b]7501;state=error:msg=fragment", || Some(owner(10)));
        assert!(visible.is_empty());
        assert_eq!(status, None);
        let (visible, status) = filter.strip(b"\x1b]7501;state=done\x07", || Some(owner(10)));
        assert!(visible.is_empty());
        assert_eq!(status.unwrap().state, Some(AgyTurnStatus::Done));
    }

    #[test]
    fn only_exact_feature_query_is_forwarded_and_only_for_the_same_owner() {
        let mut filter = AgyOscFilter::default();
        let (visible, report) = filter.strip(
            b"\x1b]7;file:///tmp\x07\x1b]7501;?:other=ignored\x07\x1b]7501;?\x07\x1b[c",
            || Some(owner(10)),
        );
        assert_eq!(visible, b"\x1b]7;file:///tmp\x07\x1b[c");
        assert_eq!(report, None);
        assert_eq!(filter.take_query().unwrap().candidate.owner, owner(10));
        let (visible, _) = filter.strip(b"\x1b]7501;?", || Some(owner(10)));
        assert!(visible.is_empty());
        let (visible, _) = filter.strip(b"\x07", || Some(owner(11)));
        assert!(visible.is_empty());
        assert!(filter.take_query().is_none());
    }

    #[test]
    fn status_reports_need_a_known_matching_process_at_both_ends() {
        let mut filter = AgyOscFilter::default();
        filter.strip(b"\x1b]", || Some(owner(10)));
        let (visible, report) = filter.strip(b"7501;state=working\x07", || Some(owner(11)));
        assert!(visible.is_empty());
        assert_eq!(report, None);
        let (_, report) = filter.strip(b"\x1b]7501;state=working\x07", || None);
        assert_eq!(report, None);
        let (_, report) = filter.strip(b"\x1b]7501;state=working\x07", || Some(owner(0)));
        assert_eq!(report, None);
        let mut samples = [Some(owner(11)), None].into_iter();
        let (_, report) = filter.strip(b"\x1b]7501;state=working\x07", || samples.next().unwrap());
        assert_eq!(report, None);
    }

    #[test]
    fn query_evidence_is_bound_to_one_pending_request_and_expires() {
        let mut display = AgyDisplay::default();
        let mut filter = AgyOscFilter::default();
        filter.strip(TERMINAL_REPLY.as_bytes(), || Some(owner(10)));
        let query = display
            .register_query(filter.take_query().unwrap())
            .unwrap();
        let other_process = AgyQueryIdentity {
            generation: owner(11).generation(),
            query_id: query.query_id.clone(),
        };
        assert!(display.claim_query(&other_process).is_none());
        let claimed = display.claim_query(&query).unwrap();
        assert_eq!(claimed.owner(), owner(10));
        assert!(display.claim_query(&query).is_none());

        let mut expired = claimed.origin.clone();
        expired.captured_at -= QUERY_LIFETIME;
        assert!(display.register_query(expired).is_none());

        display.reconcile(Some(owner(10)));
        display.reconcile(None);
        assert!(!display.query_is_current(&claimed));
    }

    #[test]
    fn ambiguous_escape_does_not_delay_text_or_change_other_terminal_sequences() {
        let mut filter = AgyOscFilter::default();
        assert_eq!(
            filter.strip(b"immediate\x1b", || None),
            (b"immediate".to_vec(), None)
        );
        assert_eq!(
            filter.strip(b"[?1049hready\x1b]75", || None),
            (b"\x1b[?1049hready".to_vec(), None)
        );
        assert_eq!(
            filter.strip(b"0;other\x07", || None),
            (b"\x1b]750;other\x07".to_vec(), None)
        );
    }

    #[test]
    fn root_clear_removes_state_without_removing_current_owner() {
        let mut filter = AgyOscFilter::default();
        let mut display = AgyDisplay::default();
        for (wire, expected) in [
            (&b"idle"[..], Some(AgyTurnStatus::Idle)),
            (&b"error"[..], Some(AgyTurnStatus::Error)),
            (&b"clear"[..], None),
        ] {
            let mut command = b"\x1b]7501;state=".to_vec();
            command.extend_from_slice(wire);
            command.push(b'\x07');
            let (_, report) = filter.strip(&command, || Some(owner(10)));
            display.record(report.unwrap());
            let current = display.reconcile(Some(owner(10))).unwrap();
            assert_eq!((current.owner, current.state), (Some(owner(10)), expected));
        }
    }

    #[test]
    fn same_process_returning_without_fresh_status_does_not_revive_late_report() {
        let mut filter = AgyOscFilter::default();
        let mut display = AgyDisplay::default();
        let (_, prior) = filter.strip(b"\x1b]7501;state=working\x07", || Some(owner(10)));
        display.record(prior.unwrap());
        assert_eq!(
            display.reconcile(Some(owner(10))).unwrap().state,
            Some(AgyTurnStatus::Working)
        );

        // reader 解完第二个报文后暂停；watcher 先确认原进程不再可归属。
        let (_, in_flight) = filter.strip(b"\x1b]7501;state=done\x07", || Some(owner(10)));
        assert_eq!(display.reconcile(None).unwrap().state, None);
        display.record(in_flight.unwrap());
        let returned = display.reconcile(Some(owner(10))).unwrap();
        assert_eq!((returned.owner, returned.state), (Some(owner(10)), None));

        let (_, fresh) = filter.strip(b"\x1b]7501;state=blocked\x07", || Some(owner(10)));
        display.record(fresh.unwrap());
        assert_eq!(
            display.reconcile(Some(owner(10))).unwrap().state,
            Some(AgyTurnStatus::Waiting)
        );
    }

    #[test]
    fn display_slots_reject_old_processes_and_keep_each_pty_independent() {
        let mut a = AgyDisplay::default();
        let mut b = AgyDisplay::default();
        assert_eq!(a.reconcile(None), None);

        a.record(StatusReport {
            origin: ReportOrigin::sample(&mut || Some(owner(10))).unwrap(),
            state: Some(AgyTurnStatus::Working),
        });
        b.record(StatusReport {
            origin: ReportOrigin::sample(&mut || Some(owner(20))).unwrap(),
            state: Some(AgyTurnStatus::Waiting),
        });
        let first = a.reconcile(Some(owner(10))).unwrap();
        assert_eq!(first.state, Some(AgyTurnStatus::Working));
        assert_eq!(
            b.reconcile(Some(owner(20))).unwrap().state,
            Some(AgyTurnStatus::Waiting)
        );
        assert_eq!(a.reconcile(Some(owner(10))), None);

        let cleared = a.reconcile(None).unwrap();
        assert_eq!((cleared.owner, cleared.state), (None, None));
        a.record(StatusReport {
            origin: ReportOrigin::sample(&mut || Some(owner(10))).unwrap(),
            state: Some(AgyTurnStatus::Done),
        });
        let replacement = a.reconcile(Some(owner(11))).unwrap();
        assert_eq!(
            (replacement.owner, replacement.state),
            (Some(owner(11)), None)
        );
        assert!(first.revision < cleared.revision && cleared.revision < replacement.revision);
        assert_eq!(a.reconcile(Some(owner(11))), None);
        assert_eq!(b.current().unwrap().state, Some(AgyTurnStatus::Waiting));

        let mut reconnected = AgyDisplay::default();
        assert_eq!(reconnected.reconcile(Some(owner(11))).unwrap().state, None);
        assert_eq!(a.current(), Some(replacement));
    }

    #[test]
    fn turn_status_as_str_covers_all_variants() {
        assert_eq!(AgyTurnStatus::Idle.as_str(), "idle");
        assert_eq!(AgyTurnStatus::Working.as_str(), "working");
        assert_eq!(AgyTurnStatus::Waiting.as_str(), "waiting");
        assert_eq!(AgyTurnStatus::Done.as_str(), "done");
        assert_eq!(AgyTurnStatus::Error.as_str(), "error");
    }
}
