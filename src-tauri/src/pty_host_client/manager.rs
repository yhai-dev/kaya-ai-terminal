#![allow(dead_code)]
//! 双宿主客户端管理器：`PtyHostManager`（Primary 复用/拉起 + 升级期 Draining 共存 + 全局状态快照）。

use kaya_pty_protocol::{host_control_dir, runtime_socket_dir};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use {
    super::conn::*,
    super::{transport::ensure_dir_0700, verify_binary_sha256_nofollow, PtyHostArtifact},
    kaya_pty_protocol::*,
    parking_lot::Mutex,
    std::collections::{HashMap, HashSet, VecDeque},
    std::os::fd::OwnedFd,
    std::process::{Command, Stdio},
    std::sync::Arc,
    std::time::{Duration, Instant},
};

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PtyHostStatusSnapshot {
    pub available: bool,
    pub host_version: Option<String>,
    pub active_host_count: usize,
    pub live_pane_ids: Vec<String>,
    pub last_error: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PtyHostPaths {
    pub control_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub terminal_dir: PathBuf,
}
pub(crate) fn canonicalize_ancestor(mut cur: &Path) -> PathBuf {
    let mut tail = Vec::new();
    while let (false, Some(n), Some(p)) = (cur.exists(), cur.file_name(), cur.parent()) {
        tail.push(n.to_os_string());
        cur = p;
    }
    let base = std::fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
    tail.into_iter().rev().fold(base, |p, s| p.join(s))
}
impl PtyHostPaths {
    pub(crate) fn for_home(home: &Path, tmp_root: &Path) -> Self {
        let c = canonicalize_ancestor(home);
        let control_dir = host_control_dir(&c);
        Self {
            runtime_dir: runtime_socket_dir(&canonicalize_ancestor(tmp_root), &control_dir),
            terminal_dir: c.join(".kaya/terminal"),
            control_dir,
        }
    }
}

#[cfg(unix)]
type Conn = Arc<HostConn>;
#[cfg(unix)]
type Res<T> = Result<T, HostErrorCode>;
#[cfg(unix)]
type Disc = (HostId, SessionSummary);
#[cfg(unix)]
#[derive(Default)]
struct ManagerInner {
    primary: Option<Conn>,
    draining: Vec<Conn>,
    panes: HashMap<PaneId, (HostId, HostSessionId)>,
    pending: Vec<(HostId, SessionSummary)>,
    exited: VecDeque<(HostId, HostSessionId)>,
    connecting: bool,
    last_error: Option<String>,
}
#[cfg(unix)]
impl ManagerInner {
    fn host(&self, hid: &HostId) -> Option<Conn> {
        self.primary
            .iter()
            .chain(&self.draining)
            .find(|c| c.host_id == *hid && c.is_alive())
            .cloned()
    }
    fn prune_dead(&mut self) -> Vec<Conn> {
        let (alive, mut dead): (Vec<_>, Vec<_>) =
            self.draining.drain(..).partition(|c| c.is_alive());
        self.draining = alive;
        if self.primary.as_ref().is_some_and(|c| !c.is_alive()) {
            dead.extend(self.primary.take());
        }
        let (p_id, dr) = (self.primary.as_ref().map(|c| &c.host_id), &self.draining);
        let live = |h: &HostId| p_id == Some(h) || dr.iter().any(|c| &c.host_id == h);
        self.panes.retain(|_, (h, _)| live(h));
        self.pending.retain(|(h, s)| {
            self.panes.get(&s.pane_id) == Some(&(h.clone(), s.host_session_id.clone()))
        });
        if !self.connecting {
            self.exited.retain(|(h, _)| live(h));
        }
        dead
    }
    fn on_exit(&mut self, hid: &HostId, hs: &HostSessionId, p: &PaneId) {
        let key = (hid.clone(), hs.clone());
        self.panes.retain(|pk, v| pk != p || v != &key);
        self.pending
            .retain(|(h, x)| h != hid || &x.pane_id != p || &x.host_session_id != hs);
        if !self.exited.contains(&key) {
            self.exited.push_front(key);
            self.exited.truncate(4096);
        }
    }
    fn merge(&mut self, p: Option<Conn>, dr: Vec<Conn>, d: Vec<Disc>) -> Vec<Conn> {
        let mut dead = Vec::new();
        if let Some(c) = p {
            dead.extend(self.primary.replace(c));
        }
        for c in dr {
            if c.is_alive() && !self.draining.iter().any(|x| x.host_id == c.host_id) {
                self.draining.push(c);
            } else {
                dead.push(c);
            }
        }
        dead.extend(self.prune_dead());
        for (hid, s) in d {
            let key = (hid.clone(), s.host_session_id.clone());
            if self.host(&key.0).is_some() && !self.exited.contains(&key) {
                self.panes.entry(s.pane_id.clone()).or_insert(key);
                if self.panes.get(&s.pane_id) == Some(&(hid.clone(), s.host_session_id.clone()))
                    && !self
                        .pending
                        .iter()
                        .any(|(h, x)| h == &hid && x.pane_id == s.pane_id)
                {
                    self.pending.push((hid, s));
                }
            }
        }
        dead
    }
    fn take_pending(&mut self) -> Vec<(HostId, SessionSummary)> {
        std::mem::take(&mut self.pending)
    }
}
#[cfg(unix)]
struct ConnectingGuard<'a>(&'a Mutex<ManagerInner>);
#[cfg(unix)]
impl Drop for ConnectingGuard<'_> {
    fn drop(&mut self) {
        let _dead = {
            let mut g = self.0.lock();
            g.connecting = false;
            g.prune_dead()
        };
    }
}
#[cfg(unix)]
pub(crate) struct PtyHostManager {
    paths: PtyHostPaths,
    artifact: Option<PtyHostArtifact>,
    client_version: String,
    on_event: HostEventCallback,
    on_disconnect: Option<HostDisconnectCallback>,
    connect_lock: Mutex<()>,
    inner: Arc<Mutex<ManagerInner>>,
}
#[cfg(unix)]
impl PtyHostManager {
    pub(crate) fn new(
        paths: PtyHostPaths,
        artifact: Option<PtyHostArtifact>,
        client_version: String,
        on_event: HostEventCallback,
    ) -> Self {
        Self::new_with_disconnect(paths, artifact, client_version, on_event, None)
    }

    pub(crate) fn new_with_disconnect(
        paths: PtyHostPaths,
        artifact: Option<PtyHostArtifact>,
        client_version: String,
        on_event: HostEventCallback,
        on_disconnect: Option<HostDisconnectCallback>,
    ) -> Self {
        let inner = Arc::new(Mutex::new(ManagerInner::default()));
        let ev_in = Arc::clone(&inner);
        let wrapped: HostEventCallback = Arc::new(move |hid, ev| {
            if let HostEvent::SessionExited {
                host_session_id: hs,
                pane_id: p,
                ..
            } = &ev
            {
                ev_in.lock().on_exit(&hid, hs, p);
            }
            on_event(hid, ev);
        });
        Self {
            paths,
            artifact,
            client_version,
            on_event: wrapped,
            on_disconnect,
            connect_lock: Mutex::new(()),
            inner,
        }
    }

    fn dial(&self, id: &HostId, p: (u32, Option<u64>, Option<&str>)) -> Res<Conn> {
        let sock = socket_path_for(&self.paths.runtime_dir, id)?;
        let tok = token_file_path(&self.paths.control_dir, id);
        HostConn::connect_with_disconnect(
            &sock,
            &tok,
            id,
            Some(p.0),
            p.1,
            p.2,
            &self.client_version,
            Arc::clone(&self.on_event),
            self.on_disconnect.clone(),
        )
    }
    pub(crate) fn dial_manifest_host(&self, host_id: &HostId) -> Res<Option<Conn>> {
        let p = &self.paths;
        let rec = {
            let _lk = ClientRegLock::acquire(&p.control_dir)?;
            load_live_manifest_strict(&p.control_dir)?
                .hosts
                .into_iter()
                .find(|h| &h.host_id == host_id)
        };
        let Some(h) = rec else { return Ok(None) };
        let (s, t) = (
            socket_path_for(&p.runtime_dir, &h.host_id)?,
            token_file_path(&p.control_dir, &h.host_id),
        );
        if Path::new(&h.socket_path) != s || Path::new(&h.token_file) != t {
            return Err(HostErrorCode::AuthFailed);
        }
        HostConn::connect(
            &s,
            &t,
            &h.host_id,
            Some(h.pid),
            Some(h.started_at),
            None,
            &self.client_version,
            Arc::new(|_, _| {}),
        )
        .map(Some)
    }
    fn with_pruned<T>(&self, f: impl FnOnce(&mut ManagerInner) -> T) -> T {
        let (out, _dead) = {
            let mut g = self.inner.lock();
            let dead = g.prune_dead();
            (f(&mut g), dead)
        };
        out
    }
    pub(crate) fn connect_existing_and_ensure_primary(&self) -> Res<Vec<SessionSummary>> {
        self.connect_existing_and_ensure_primary_tagged()
            .map(|v| v.into_iter().map(|(_, s)| s).collect())
    }
    pub(crate) fn connect_existing_and_ensure_primary_tagged(
        &self,
    ) -> Res<Vec<(HostId, SessionSummary)>> {
        let _serial = self.connect_lock.lock();
        let Some(art) = self.artifact.as_ref() else {
            self.with_pruned(|g| g.last_error = Some("pty_host_artifact_missing".into()));
            return Err(HostErrorCode::NotFound);
        };
        let known = self.with_pruned(|g| {
            if g.primary.is_some() {
                Err(g.take_pending())
            } else {
                g.connecting = true;
                Ok(g.draining
                    .iter()
                    .map(|c| c.host_id.clone())
                    .collect::<Vec<_>>())
            }
        });
        let Ok(known) = known else {
            return Ok(known.unwrap_err());
        };
        let _cg = ConnectingGuard(&self.inner);
        let (p, sha) = (&self.paths, art.sha256.as_str());
        ensure_dir_0700(&p.control_dir)?;
        ensure_dir_0700(&p.runtime_dir)?;
        ensure_dir_0700(&p.terminal_dir)?;
        let records = {
            let _lock = ClientRegLock::acquire(&p.control_dir)?;
            load_live_manifest_strict(&p.control_dir)?.hosts
        };
        let (mut primary, mut dr, mut zd, mut disc) = (None, Vec::new(), Vec::new(), Vec::new());
        for h in records {
            let Ok(sock) = socket_path_for(&p.runtime_dir, &h.host_id) else {
                continue;
            };
            let tok = token_file_path(&p.control_dir, &h.host_id);
            if known.contains(&h.host_id)
                || Path::new(&h.socket_path) != sock
                || Path::new(&h.token_file) != tok
            {
                continue;
            }
            let want_p = h.role == HostRole::Primary
                && primary.is_none()
                && h.binary_sha256.eq_ignore_ascii_case(sha);
            let peer = (h.pid, Some(h.started_at), want_p.then_some(sha));
            let Ok(c) = self.dial(&h.host_id, peer) else {
                continue;
            };
            let before = disc.len();
            for s in c.initial_sessions.iter().filter(|s| s.alive) {
                disc.push((c.host_id.clone(), s.clone()));
            }
            match (want_p, disc.len() > before) {
                (true, _) => primary = Some(c),
                (_, true) => dr.push(c),
                _ => zd.push(c),
            }
        }
        {
            let _lock = ClientRegLock::acquire(&p.control_dir)?;
            let mut m = load_live_manifest_strict(&p.control_dir)?;
            let (el, prev) = (primary.as_ref().map(|c| &c.host_id), m.hosts.clone());
            m.hosts
                .iter_mut()
                .filter(|h| el != Some(&h.host_id))
                .for_each(|h| h.role = HostRole::Draining);
            if m.hosts != prev {
                write_manifest_atomic(&p.control_dir, &m)?;
            }
        }
        zd.iter().for_each(|c| c.close_client());
        let err = primary
            .is_none()
            .then(|| self.spawn_primary(art).map(|c| primary = Some(c)).err())
            .flatten();
        let (res, _dead) = {
            let mut g = self.inner.lock();
            let dead = g.merge(primary, dr, disc);
            g.last_error = err.map(|e| format!("pty_host_spawn_failed:{e:?}"));
            (err.map_or_else(|| Ok(g.take_pending()), Err), dead)
        };
        res
    }
    fn spawn_primary(&self, art: &PtyHostArtifact) -> Res<Conn> {
        let sha = verify_binary_sha256_nofollow(&art.source_path, &art.sha256)?;
        let uid = uuid::Uuid::new_v4().simple().to_string();
        let hid = HostId::parse(&format!("h-{}", &uid[..12]))?;
        let p = &self.paths;
        let sock = socket_path_for(&p.runtime_dir, &hid)?;
        let tok = token_file_path(&p.control_dir, &hid);
        let mut cmd = Command::new(&art.source_path);
        cmd.args(["--daemonize", "--idle-grace-ms", "5000"])
            .args(["--host-id", hid.as_str(), "--binary-version", &art.version])
            .args(["--binary-sha256", &sha]);
        cmd.arg("--control-dir").arg(&p.control_dir);
        cmd.arg("--runtime-dir").arg(&p.runtime_dir);
        cmd.arg("--terminal-dir").arg(&p.terminal_dir);
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| HostErrorCode::IoFatal)?;
        let (pid, dl) = (child.id(), Instant::now() + Duration::from_secs(3));
        while Instant::now() < dl {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return Err(HostErrorCode::IoFatal);
            }
            if sock.exists() && tok.exists() {
                if let Ok(c) = self.dial(&hid, (pid, None, Some(&sha))) {
                    let _ = std::thread::spawn(move || child.wait());
                    return Ok(c);
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = (child.kill(), child.wait());
        Err(HostErrorCode::Timeout)
    }

    pub(crate) fn primary_conn(&self) -> Res<Conn> {
        self.with_pruned(|g| g.primary.clone().ok_or(HostErrorCode::SessionClosed))
    }
    pub(crate) fn conn_for_host(&self, host_id: &HostId) -> Option<Conn> {
        self.with_pruned(|g| g.host(host_id))
    }
    pub(crate) fn has_live_conn(&self, host_id: &HostId) -> bool {
        let g = self.inner.lock();
        g.primary
            .iter()
            .chain(&g.draining)
            .any(|c| c.host_id == *host_id && c.is_alive())
    }

    /// 单宿主断连自愈：仅在目标 `host_id` 仍在 `registry.json` 且进程存活时重连。
    /// 在 `connect_lock` 内复检 `conn_for_host`，已恢复则返回 `Some((existing, false))` 避免重复拨号；
    /// 仅实际完成重连的调用方返回 `Some((conn, true))`；宿主确已退出则返回 `None` 维持 Degraded 语义。
    pub(crate) fn reconnect_live_host(&self, host_id: &HostId) -> Option<(Conn, bool)> {
        let _serial = self.connect_lock.lock();
        if let Some(existing) = self.conn_for_host(host_id) {
            return Some((existing, false));
        }
        let p = &self.paths;
        let h = {
            let _lk = ClientRegLock::acquire(&p.control_dir).ok()?;
            load_live_manifest_strict(&p.control_dir)
                .ok()?
                .hosts
                .into_iter()
                .find(|h| &h.host_id == host_id)?
        };
        let sock = socket_path_for(&p.runtime_dir, &h.host_id).ok()?;
        let tok = token_file_path(&p.control_dir, &h.host_id);
        if Path::new(&h.socket_path) != sock || Path::new(&h.token_file) != tok {
            return None;
        }
        let want_primary = h.role == HostRole::Primary
            && self
                .artifact
                .as_ref()
                .is_some_and(|a| h.binary_sha256.eq_ignore_ascii_case(&a.sha256));
        let exp_sha = want_primary
            .then(|| self.artifact.as_ref().map(|a| a.sha256.as_str()))
            .flatten();
        // 拨号期间保持 `connecting=true`，避免事件线程提前投递的 `SessionExited` 被 `prune_dead` 误驱逐。
        self.with_pruned(|g| g.connecting = true);
        let _cg = ConnectingGuard(&self.inner);
        let conn = self
            .dial(&h.host_id, (h.pid, Some(h.started_at), exp_sha))
            .ok()?;
        if !conn.is_alive() {
            return None;
        }
        let _dead = {
            let mut g = self.inner.lock();
            let mut dead = g.prune_dead();
            if want_primary && g.primary.is_none() {
                g.primary = Some(Arc::clone(&conn));
                g.last_error = None;
            } else if !g.draining.iter().any(|c| c.host_id == conn.host_id) {
                g.draining.push(Arc::clone(&conn));
            } else {
                dead.push(Arc::clone(&conn));
            }
            for s in conn.initial_sessions.iter().filter(|s| s.alive) {
                let key = (conn.host_id.clone(), s.host_session_id.clone());
                if g.host(&key.0).is_some() && !g.exited.contains(&key) {
                    g.panes.entry(s.pane_id.clone()).or_insert(key);
                }
            }
            dead
        };
        Some((conn, true))
    }
    pub(crate) fn conn_for_pane(&self, pane_id: &PaneId) -> Option<(Conn, HostSessionId)> {
        self.with_pruned(|g| {
            let (hid, hs) = g.panes.get(pane_id)?.clone();
            g.host(&hid).map(|c| (c, hs))
        })
    }
    pub(crate) fn register_pane(&self, pane: PaneId, host: HostId, hs: HostSessionId) {
        self.with_pruned(|g| {
            let key = (host, hs);
            if g.host(&key.0).is_some() && !g.exited.contains(&key) {
                g.panes.insert(pane, key);
            }
        });
    }
    pub(crate) fn unregister_pane(&self, pane_id: &PaneId) {
        self.inner.lock().panes.remove(pane_id);
    }
    pub(crate) fn unregister_pane_if_match(
        &self,
        pane_id: &PaneId,
        host_id: &HostId,
        hs: &HostSessionId,
    ) -> bool {
        let mut g = self.inner.lock();
        let matched = g
            .panes
            .get(pane_id)
            .is_some_and(|(h, s)| h == host_id && s == hs);
        if matched {
            g.panes.remove(pane_id);
        }
        matched
    }
    pub(crate) fn restore_pending(&self, list: Vec<(HostId, SessionSummary)>) {
        self.with_pruned(|g| {
            for (hid, s) in list {
                let key = (hid.clone(), s.host_session_id.clone());
                if g.panes.get(&s.pane_id) == Some(&key)
                    && !g
                        .pending
                        .iter()
                        .any(|(h, x)| h == &hid && x.pane_id == s.pane_id)
                {
                    g.pending.push((hid, s));
                }
            }
        });
    }
    pub(crate) fn unregister_session_if_match(&self, host_id: &HostId, hs: &HostSessionId) {
        self.with_pruned(|g| {
            let key = (host_id.clone(), hs.clone());
            g.panes.retain(|_, v| v != &key);
            g.pending
                .retain(|(h, s)| h != host_id || &s.host_session_id != hs);
        });
    }
    pub(crate) fn rpc_pane(
        &self,
        p: &PaneId,
        f: impl FnOnce(HostSessionId) -> ControlRequest,
        t: Duration,
    ) -> Res<(ControlResponse, Option<OwnedFd>)> {
        let (c, hs) = self.conn_for_pane(p).ok_or(HostErrorCode::NotFound)?;
        c.rpc(&f(hs), t)
    }
    pub(crate) fn detach_all_clients(&self) {
        let _serial = self.connect_lock.lock();
        self.take_all_conns().iter().for_each(|c| c.close_client());
    }
    pub(crate) fn shutdown_all(&self, timeout_ms: u64) -> u32 {
        self.shutdown_all_hosts(timeout_ms).0
    }
    pub(crate) fn shutdown_all_hosts(
        &self,
        timeout_ms: u64,
    ) -> (
        u32,
        Vec<HostId>,
        Vec<(HostId, HostSessionId, Option<PaneId>)>,
    ) {
        let _serial = self.connect_lock.lock();
        let wait = Duration::from_millis(timeout_ms.clamp(500, 10_000) + 1_000);
        let req = ControlRequest::ShutdownAll { timeout_ms };
        let (conns, routed, pending, mut exited) = {
            let g = &mut *self.inner.lock();
            g.connecting = true;
            let r: Vec<_> = g.panes.drain().map(|(p, (h, s))| (h, s, p)).collect();
            let (p, e) = (
                std::mem::take(&mut g.pending),
                std::mem::take(&mut g.exited),
            );
            (
                g.draining
                    .drain(..)
                    .chain(g.primary.take())
                    .collect::<Vec<_>>(),
                r,
                p,
                e,
            )
        };
        let _cg = ConnectingGuard(&self.inner);
        let (mut acc, mut closed, mut failed) = (0u32, Vec::new(), Vec::new());
        for c in conns {
            let ok = match c.rpc(&req, wait) {
                Ok((ControlResponse::ShutdownAck { closed_sessions }, _)) => {
                    acc = acc.saturating_add(closed_sessions);
                    closed.push(c.host_id.clone());
                    true
                }
                _ => false,
            };
            c.close_client();
            if !ok {
                failed.push(c);
            }
        }
        // 所有 HostConn 接收/事件线程均已 join，收口 ShutdownAll 期间到达的 SessionExited。
        exited.extend(std::mem::take(&mut self.inner.lock().exited));
        let (mut seen, mut unclosed) = (HashSet::new(), Vec::new());
        let mut push_one = |h: HostId, s: HostSessionId, p: PaneId| {
            let k = (h.clone(), s.clone());
            if !closed.contains(&h) && !exited.contains(&k) && seen.insert(k) {
                unclosed.push((h, s, Some(p)));
            }
        };
        for c in failed {
            for s in c.initial_sessions.iter().filter(|s| s.alive) {
                push_one(
                    c.host_id.clone(),
                    s.host_session_id.clone(),
                    s.pane_id.clone(),
                );
            }
        }
        routed.into_iter().for_each(|(h, s, p)| push_one(h, s, p));
        pending
            .into_iter()
            .for_each(|(h, s)| push_one(h, s.host_session_id, s.pane_id));
        (acc, closed, unclosed)
    }
    #[cfg(test)]
    pub(crate) fn exited_len(&self) -> usize {
        self.inner.lock().exited.len()
    }
    fn take_all_conns(&self) -> Vec<Conn> {
        let g = &mut *self.inner.lock();
        g.panes.clear();
        g.pending.clear();
        g.exited.clear();
        g.draining.drain(..).chain(g.primary.take()).collect()
    }
    pub(crate) fn status_snapshot(&self) -> PtyHostStatusSnapshot {
        self.with_pruned(|g| {
            let mut ids: Vec<_> = g.panes.keys().map(|p| p.as_str().to_owned()).collect();
            ids.sort();
            PtyHostStatusSnapshot {
                available: g.primary.is_some(),
                host_version: g.primary.as_ref().map(|c| c.binary_version.clone()),
                active_host_count: usize::from(g.primary.is_some()) + g.draining.len(),
                live_pane_ids: ids,
                last_error: g.last_error.clone(),
            }
        })
    }
}
