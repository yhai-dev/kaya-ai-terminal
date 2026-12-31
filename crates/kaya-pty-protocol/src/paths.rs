use crate::types::{HostErrorCode, HostId, MAX_UNIX_SOCKET_PATH_BYTES};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

fn sha256_hex_12(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(12);
    for byte in &digest[..6] {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

pub fn host_control_dir(home: &Path) -> PathBuf {
    home.join(".kaya-host").join("pty-host")
}

pub fn registry_path(control_dir: &Path) -> PathBuf {
    control_dir.join("registry.json")
}

pub fn registry_lock_path(control_dir: &Path) -> PathBuf {
    control_dir.join("registry.lock")
}

pub fn token_file_path(control_dir: &Path, host_id: &HostId) -> PathBuf {
    control_dir.join(format!("token-{}.key", host_id.as_str()))
}

pub fn runtime_socket_dir(tmp_root: &Path, canonical_control_dir: &Path) -> PathBuf {
    let hex = sha256_hex_12(canonical_control_dir.as_os_str().as_encoded_bytes());
    tmp_root.join(format!("kp-{hex}"))
}

pub fn socket_path_for(runtime_dir: &Path, host_id: &HostId) -> Result<PathBuf, HostErrorCode> {
    let hex = sha256_hex_12(host_id.as_str().as_bytes());
    let path = runtime_dir.join(format!("{hex}.s"));
    if path.as_os_str().as_encoded_bytes().len() > MAX_UNIX_SOCKET_PATH_BYTES {
        return Err(HostErrorCode::PathTooLong);
    }
    Ok(path)
}
