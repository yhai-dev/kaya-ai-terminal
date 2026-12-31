//! 按确认时的目录约束 `agy -c`，证据只在本机续聊票内使用。

use kaya_core::agents::instance::InstanceIdentity;

pub(super) fn expected_command(catalog: &kaya_core::agents::catalog::Catalog) -> Option<String> {
    catalog
        .antigravity_resume_command()
        .map(|command| format!("{command}\r"))
}

pub(super) fn windows_baked_command_matches(
    expected_command: Option<&str>,
    baked_command: Option<&str>,
) -> bool {
    expected_command.is_some() && expected_command == baked_command
}

pub(super) struct Directory {
    #[cfg(unix)]
    canonical: std::path::PathBuf,
    #[cfg(windows)]
    proof: String,
    #[cfg(windows)]
    proof_path: std::path::PathBuf,
}

impl Directory {
    pub(super) fn new(
        cwd: &str,
        #[cfg(windows)] init_dir: Option<&std::path::Path>,
    ) -> Option<Self> {
        if cwd.is_empty() || cwd.len() > 32_768 || cwd.contains('\0') {
            return None;
        }
        #[cfg(unix)]
        {
            let path = std::path::Path::new(cwd);
            if !path.is_absolute() {
                return None;
            }
            let canonical = path.canonicalize().ok()?;
            canonical.is_dir().then_some(Self { canonical })
        }
        #[cfg(windows)]
        {
            let init_dir = init_dir?;
            Some(Self {
                proof: powershell_directory_proof(cwd, init_dir.file_name()?.to_str()?)?,
                proof_path: init_dir.join("agy-resume.cwd"),
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            None
        }
    }

    pub(super) fn command<'a>(
        &self,
        expected_command: &'a str,
        baked_command: Option<&str>,
    ) -> Option<std::borrow::Cow<'a, str>> {
        #[cfg(windows)]
        {
            if !windows_baked_command_matches(Some(expected_command), baked_command) {
                return None;
            }
            Some(format!("Invoke-KayaAgyDirectoryResume {}\r", self.proof).into())
        }
        #[cfg(not(windows))]
        {
            let _ = baked_command;
            Some(expected_command.into())
        }
    }

    pub(super) fn matches(
        &self,
        _fd: &kaya_core::pty::FgDetectFd,
        shell_pid: Option<u32>,
        expected: &str,
    ) -> bool {
        let Some(pid) = shell_pid
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|pid| *pid > 0)
        else {
            return false;
        };
        let identity = InstanceIdentity {
            pid,
            started_at: kaya_core::agents::instance::process_started_at(pid),
        };
        if identity.started_at == 0 || identity.generation() != expected {
            return false;
        }
        #[cfg(unix)]
        {
            use kaya_core::agents::instance::{foreground_instance_for_fd, process_cwd};
            process_cwd(identity)
                .and_then(|cwd| std::path::Path::new(&cwd).canonicalize().ok())
                .is_some_and(|cwd| cwd == self.canonical)
                && foreground_instance_for_fd(_fd) == Some(identity)
        }
        #[cfg(windows)]
        {
            use std::io::Read;
            // PowerShell 的可执行文件继承 runspace 的 FileSystem 目录。PEB 中
            // 的进程 cwd 在 `Set-Location` 后仍可能保持原值。
            let mut proof = Vec::new();
            std::fs::File::open(&self.proof_path)
                .and_then(|file| file.take(65).read_to_end(&mut proof))
                .is_ok()
                && proof == self.proof.as_bytes()
        }
        #[cfg(not(any(unix, windows)))]
        {
            false
        }
    }
}

#[cfg(any(windows, test))]
fn powershell_directory_proof(cwd: &str, session_salt: &str) -> Option<String> {
    use sha2::{Digest, Sha256};

    let [drive, b':', b'/' | b'\\', ..] = cwd.as_bytes() else {
        return None;
    };
    if !drive.is_ascii_alphabetic() {
        return None;
    }
    let path = cwd.replace('\\', "/");
    Some(format!(
        "{:x}",
        Sha256::digest(format!("{session_salt}\0{path}"))
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn powershell_proof_matches_osc7_paths_with_spaces_and_unicode() {
        let key = "kaya-session-one";
        let proof = powershell_directory_proof(r"C:\Work\带 空格", key).unwrap();
        assert_eq!(
            powershell_directory_proof("C:/Work/带 空格", key),
            Some(proof.clone())
        );
        assert_ne!(
            powershell_directory_proof("C:/Work/other", key),
            Some(proof.clone())
        );
        assert_ne!(
            powershell_directory_proof("C:/Work/带 空格", "kaya-session-two"),
            Some(proof)
        );
        assert!(powershell_directory_proof("C:relative", key).is_none());
        assert!(powershell_directory_proof(r"\\server\share", key).is_none());
        assert!(powershell_directory_proof(r"HKCU:\Users", key).is_none());
        assert!(powershell_directory_proof(r"C:\Work\foo`bar", key).is_some());
    }

    #[test]
    fn windows_baked_command_matches_requires_matching_some() {
        assert!(windows_baked_command_matches(
            Some("agy -c\r"),
            Some("agy -c\r")
        ));
        assert!(windows_baked_command_matches(
            Some("my-agy -c\r"),
            Some("my-agy -c\r")
        ));
        assert!(!windows_baked_command_matches(
            Some("my-agy -c\r"),
            Some("agy -c\r")
        ));
        assert!(!windows_baked_command_matches(Some("agy -c\r"), None));
        assert!(!windows_baked_command_matches(None, Some("agy -c\r")));
        assert!(!windows_baked_command_matches(None, None));
    }
}
