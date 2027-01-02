//! 桌面 `DesktopShellTool` 闭式 macOS Seatbelt SBPL 生成器、白名单环境组装与 256 KiB 有界输出缓冲。
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::collections::{HashMap, VecDeque};
use std::path::Path;
#[cfg(target_os = "macos")]
use std::{collections::BTreeSet, path::PathBuf};

#[cfg(target_os = "macos")]
use crate::chat_runtime::codex_ecosystem_config::HOST_CONTROL_KAYA_SUBPATHS;
#[cfg(target_os = "macos")]
use crate::chat_runtime::codex_launch::escape_sbpl_literal;
use crate::chat_runtime::codex_launch::{merge_desktop_path, PROD_GATEWAY_TOKEN_ENV};

pub(crate) const HEAD_CAP: usize = 64 * 1024;
pub(crate) const TAIL_CAP: usize = 192 * 1024;

/// 有界流式输出缓冲：常驻内存 ≤ 256 KiB，超限时保留头 64 KiB + 截断说明 + 尾 192 KiB。
#[derive(Default)]
pub(crate) struct BoundedOutputBuffer {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total: usize,
}

impl BoundedOutputBuffer {
    pub(crate) fn push(&mut self, mut chunk: &[u8]) {
        self.total = self.total.saturating_add(chunk.len());
        let room = HEAD_CAP.saturating_sub(self.head.len()).min(chunk.len());
        self.head.extend_from_slice(&chunk[..room]);
        chunk = &chunk[room..];
        if chunk.len() >= TAIL_CAP {
            self.tail.clear();
            self.tail.extend(&chunk[chunk.len() - TAIL_CAP..]);
        } else if !chunk.is_empty() {
            let drop_n = (self.tail.len() + chunk.len()).saturating_sub(TAIL_CAP);
            self.tail.drain(..drop_n);
            self.tail.extend(chunk);
        }
    }

    pub(crate) fn finish(self) -> (String, bool) {
        if self.total <= HEAD_CAP + TAIL_CAP {
            let mut all = self.head;
            all.extend(self.tail);
            return (String::from_utf8_lossy(&all).into_owned(), false);
        }
        let dropped = self.total - self.head.len() - self.tail.len();
        let tail = Vec::from(self.tail);
        let h = String::from_utf8_lossy(&self.head);
        let t = String::from_utf8_lossy(&tail);
        let total = self.total;
        (
            format!(
                "{h}\n... [output truncated: {dropped} bytes omitted, total {total} bytes] ...\n{t}"
            ),
            true,
        )
    }
}

#[cfg(target_os = "macos")]
fn norm_sbpl_path(path: &Path) -> PathBuf {
    let (mut cur, mut tail) = (path, Vec::new());
    while std::fs::canonicalize(cur).is_err() {
        let (Some(p), Some(n)) = (cur.parent(), cur.file_name()) else {
            return path.to_path_buf();
        };
        tail.push(n);
        cur = p;
    }
    let base = std::fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
    tail.into_iter().rev().fold(base, |a, s| a.join(s))
}

#[cfg(target_os = "macos")]
fn lexical_norm(path: &Path) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => norm_sbpl_path(parent).join(name),
        _ => path.to_path_buf(),
    }
}

/// 生成 macOS Seatbelt 闭式 SBPL（严格遵循 last-match-wins：先 `allow`，末尾追加宿主控制面 `deny`）。
#[cfg(target_os = "macos")]
pub(crate) fn build_desktop_shell_sbpl(
    writable_cwd: Option<&Path>,
    ext_tmp: &Path,
    kaya: &Path,
    home: Option<&Path>,
) -> String {
    let mut s = String::from(
        "(version 1)\n(allow default)\n(deny file-write* (with no-log))\n\
         (deny file-link file-clone (with no-log))\n\
         (allow file-write* (literal \"/dev/null\") (literal \"/dev/dtracehelper\") (literal \"/dev/tty\")",
    );
    let writable = writable_cwd.map(|cwd| {
        BTreeSet::from([
            norm_sbpl_path(cwd),
            norm_sbpl_path(Path::new("/private/tmp")),
            norm_sbpl_path(ext_tmp),
        ])
    });
    if let Some(roots) = &writable {
        for r in roots {
            s.push_str(&format!(" (subpath \"{}\")", escape_sbpl_literal(r)));
        }
    }
    s.push_str(")\n");
    if let Some(roots) = &writable {
        s.push_str("(allow file-link file-clone");
        for r in roots {
            s.push_str(&format!(" (subpath \"{}\")", escape_sbpl_literal(r)));
        }
        s.push_str(")\n");
    }
    let mut deny = BTreeSet::new();
    let derived = kaya
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|x| x.eq_ignore_ascii_case(".kaya"))
        .and_then(|_| kaya.parent());
    for h in [home, derived].into_iter().flatten() {
        for root in BTreeSet::from([lexical_norm(h), norm_sbpl_path(h)]) {
            let raw = root.join(".kaya-host");
            deny.insert(raw.clone());
            deny.insert(norm_sbpl_path(&raw));
        }
    }
    for root in BTreeSet::from([lexical_norm(kaya), norm_sbpl_path(kaya)]) {
        for sub in HOST_CONTROL_KAYA_SUBPATHS {
            let raw = root.join(sub);
            deny.insert(raw.clone());
            deny.insert(norm_sbpl_path(&raw));
        }
    }
    s.push_str(
        "(deny file-read* file-write* file-link file-clone file-map-executable process-exec (with no-log)",
    );
    for p in &deny {
        s.push_str(&format!(" (subpath \"{}\")", escape_sbpl_literal(p)));
    }
    s.push_str(")\n");
    let mut unlink_ancestors = BTreeSet::new();
    for p in &deny {
        for anc in p.ancestors().skip(1) {
            if anc != Path::new("/") && !anc.as_os_str().is_empty() {
                unlink_ancestors.insert(anc.to_path_buf());
            }
        }
    }
    if !unlink_ancestors.is_empty() {
        s.push_str("(deny file-write-unlink (with no-log)");
        for anc in unlink_ancestors {
            s.push_str(&format!(" (literal \"{}\")", escape_sbpl_literal(&anc)));
        }
        s.push_str(")\n");
    }
    s
}

/// 组装桌面 Shell 环境变量：合并登录 `PATH` 与诊断兜底路径，显式剥离全部网关内部令牌变量。
pub(crate) fn build_desktop_shell_env(
    env_snapshot: &HashMap<String, String>,
    user_home: Option<&Path>,
    ext_tmp: &Path,
) -> HashMap<String, String> {
    let blocked = |k: &str| {
        k.eq_ignore_ascii_case(PROD_GATEWAY_TOKEN_ENV)
            || k.to_ascii_uppercase().starts_with("KAYA_CODEX_GATEWAY_")
    };
    let (mut map, mut parent_path, mut snap_path) = (HashMap::new(), None, None);
    for (k, v) in std::env::vars() {
        if k == "PATH" {
            parent_path = Some(v);
        } else if !blocked(&k) {
            map.insert(k, v);
        }
    }
    for (k, v) in env_snapshot {
        if k == "PATH" {
            snap_path = Some(v.as_str());
        } else if !blocked(k) {
            map.insert(k.clone(), v.clone());
        }
    }
    map.insert(
        "PATH".into(),
        merge_desktop_path(snap_path, parent_path.as_deref()),
    );
    map.insert("TMPDIR".into(), ext_tmp.to_string_lossy().into_owned());
    if let Some(h) = user_home {
        map.insert("HOME".into(), h.to_string_lossy().into_owned());
    }
    map
}

#[cfg(test)]
#[path = "desktop_shell_sbpl_test.rs"]
mod tests;
