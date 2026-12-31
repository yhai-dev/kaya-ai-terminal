//! 单连接一条消息；错误仅固定码，原始 Hook 内容绝不进入日志。

use crate::adapters::{ADAPTER_SCHEMA_V2, EVENT_CONTRACT_REVISION};
use crate::native::{sample_process, NativeProcessIdentity, ProcessSample};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// WireMessage 自身的信封版本；与 adapter 配置协议、事件契约是两个独立轴。
pub const WIRE_SCHEMA_VERSION: u32 = 2;
pub const MAX_STDIN_BYTES: usize = 1024 * 1024;
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024;
pub const HELPER_DEADLINE: Duration = Duration::from_millis(250);
pub const CONNECTION_DEADLINE: Duration = Duration::from_millis(100);

/// v2 wire：事件或固定拒绝恰好一个，版本号不再参与接收判断。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireMessage {
    pub schema_version: u32,
    pub collector_epoch: String,
    pub installation_id: String,
    pub consent_revision: u64,
    pub agent_id: String,
    pub adapter_schema: u32,
    pub contract_revision: u32,
    /// 只接受 helper 归一后的白名单结构；Collector 再验证 schema。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<serde_json::Value>,
    /// 归一化失败时只允许固定短码，原始 payload 与自由文本原因绝不上 wire。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejection: Option<WireRejection>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireRejection {
    NormalizeRejected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointDescriptor {
    pub schema_version: u32,
    pub collector_epoch: String,
    pub namespace: String,
    pub owner: NativeProcessIdentity,
    pub owner_uid: u32,
    pub socket_path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportError {
    Unsupported,
    Unavailable,
    Identity,
    Permission,
    Protocol,
    Oversize,
    Busy,
    Timeout,
}

fn hash_path(path: &Path) -> String {
    format!("{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes()))
}

fn valid_message(message: &WireMessage, epoch: &str) -> bool {
    let safe = |value: &str, max| {
        !value.is_empty()
            && value.len() <= max
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
    };
    message.schema_version == WIRE_SCHEMA_VERSION
        && message.collector_epoch == epoch
        && safe(&message.installation_id, 128)
        && safe(&message.agent_id, 32)
        && message.consent_revision > 0
        && message.adapter_schema == ADAPTER_SCHEMA_V2
        && message.contract_revision == EVENT_CONTRACT_REVISION
        && (message.event.is_some() != message.rejection.is_some())
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::os::{
        fd::AsRawFd,
        unix::{
            fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    };

    fn private_directory(path: &Path) -> Result<(), TransportError> {
        let metadata = std::fs::symlink_metadata(path).map_err(|_| TransportError::Permission)?;
        if !metadata.is_dir()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
        {
            return Err(TransportError::Permission);
        }
        Ok(())
    }

    fn private_file(path: &Path) -> Result<File, TransportError> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .map_err(|_| TransportError::Unavailable)?;
        let metadata = file.metadata().map_err(|_| TransportError::Permission)?;
        if !metadata.is_file()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
            || metadata.len() > MAX_MESSAGE_BYTES as u64
        {
            return Err(TransportError::Permission);
        }
        Ok(file)
    }

    fn read_descriptor(path: &Path) -> Result<EndpointDescriptor, TransportError> {
        let mut bytes = Vec::new();
        private_file(path)?
            .take((MAX_MESSAGE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| TransportError::Unavailable)?;
        if bytes.len() > MAX_MESSAGE_BYTES {
            return Err(TransportError::Oversize);
        }
        serde_json::from_slice(&bytes).map_err(|_| TransportError::Protocol)
    }

    /// 校验当前进程拥有的 collector 快照；供隔离 PTY 收紧策略使用。
    /// 不信任文件中的路径，必须与 owner 的内存快照和确定性路径一致。
    pub fn verified_owned_socket_path(
        descriptor: &EndpointDescriptor,
        root: &Path,
        epoch: &str,
    ) -> Option<PathBuf> {
        private_directory(root).ok()?;
        let root = root.canonicalize().ok()?;
        let uid = unsafe { libc::geteuid() };
        let owner = sample_process(std::process::id())?;
        if descriptor.schema_version != 1
            || descriptor.collector_epoch != epoch
            || descriptor.namespace != hash_path(&root)
            || descriptor.owner_uid != uid
            || owner.user_id != uid
            || descriptor.owner != owner.identity
            || read_descriptor(&root.join("collector.json")).ok()? != *descriptor
        {
            return None;
        }
        let direct = root.join("collector.sock");
        let expected = if direct.as_os_str().as_encoded_bytes().len() >= 100 {
            PathBuf::from(format!(
                "/tmp/kaya-observer-{uid}-{}",
                &descriptor.namespace[..16]
            ))
            .join("collector.sock")
        } else {
            direct
        };
        if descriptor.socket_path != expected {
            return None;
        }
        private_directory(expected.parent()?).ok()?;
        let metadata = std::fs::symlink_metadata(&expected).ok()?;
        if !metadata.file_type().is_socket()
            || metadata.uid() != uid
            || metadata.mode() & 0o077 != 0
        {
            return None;
        }
        expected.canonicalize().ok()
    }

    fn read_exact_until(
        stream: &mut UnixStream,
        mut bytes: &mut [u8],
        deadline: Instant,
    ) -> Result<(), TransportError> {
        while !bytes.is_empty() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(TransportError::Timeout);
            }
            stream
                .set_read_timeout(Some(remaining))
                .map_err(|_| TransportError::Unavailable)?;
            match stream.read(bytes) {
                Ok(0) => return Err(TransportError::Protocol),
                Ok(size) => bytes = &mut bytes[size..],
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(TransportError::Timeout),
            }
        }
        Ok(())
    }

    pub fn peer_identity(stream: &UnixStream) -> Result<ProcessSample, TransportError> {
        #[cfg(target_os = "macos")]
        let (pid, uid) = {
            let mut pid: libc::pid_t = 0;
            let mut len = std::mem::size_of_val(&pid) as libc::socklen_t;
            let mut uid = 0;
            let mut gid = 0;
            // SAFETY: 内核对端 PID / euid；绝不使用 payload 中自报身份。
            if unsafe {
                libc::getsockopt(
                    stream.as_raw_fd(),
                    0,
                    libc::LOCAL_PEERPID,
                    (&mut pid as *mut libc::pid_t).cast(),
                    &mut len,
                )
            } != 0
                || unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0
            {
                return Err(TransportError::Identity);
            }
            (pid as u32, uid)
        };
        #[cfg(target_os = "linux")]
        let (pid, uid) = {
            let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
            let mut len = std::mem::size_of_val(&cred) as libc::socklen_t;
            if unsafe {
                libc::getsockopt(
                    stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_PEERCRED,
                    (&mut cred as *mut libc::ucred).cast(),
                    &mut len,
                )
            } != 0
            {
                return Err(TransportError::Identity);
            }
            (cred.pid as u32, cred.uid)
        };
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        return Err(TransportError::Unsupported);
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            if uid != unsafe { libc::geteuid() } {
                return Err(TransportError::Identity);
            }
            let sample = sample_process(pid).ok_or(TransportError::Identity)?;
            if sample.user_id != uid {
                return Err(TransportError::Identity);
            }
            Ok(sample)
        }
    }

    /// owner 锁一直持有至 socket/descriptor 清理结束；固定 lock inode 不删除。
    pub struct CollectorEndpoint {
        listener: UnixListener,
        descriptor: EndpointDescriptor,
        descriptor_path: PathBuf,
        _lock: File,
    }

    impl CollectorEndpoint {
        pub fn bind(root: &Path, epoch: &str) -> Result<Self, TransportError> {
            private_directory(root)?;
            let root = root
                .canonicalize()
                .map_err(|_| TransportError::Permission)?;
            let lock = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(root.join("collector.lock"))
                .map_err(|_| TransportError::Permission)?;
            let meta = lock.metadata().map_err(|_| TransportError::Permission)?;
            if !meta.is_file()
                || meta.uid() != unsafe { libc::geteuid() }
                || meta.mode() & 0o077 != 0
            {
                return Err(TransportError::Permission);
            }
            // SAFETY: lock fd 保持存活；竞争时不等待，不删除现有端点。
            if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return Err(TransportError::Busy);
            }
            let namespace = hash_path(&root);
            let mut socket_path = root.join("collector.sock");
            if socket_path.as_os_str().as_encoded_bytes().len() >= 100 {
                let short_root = PathBuf::from(format!(
                    "/tmp/kaya-observer-{}-{}",
                    unsafe { libc::geteuid() },
                    &namespace[..16]
                ));
                use std::os::unix::fs::DirBuilderExt;
                match std::fs::DirBuilder::new().mode(0o700).create(&short_root) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(_) => return Err(TransportError::Permission),
                }
                private_directory(&short_root)?;
                socket_path = short_root.join("collector.sock");
            }
            if let Ok(meta) = std::fs::symlink_metadata(&socket_path) {
                if !meta.file_type().is_socket() || meta.uid() != unsafe { libc::geteuid() } {
                    return Err(TransportError::Permission);
                }
                std::fs::remove_file(&socket_path).map_err(|_| TransportError::Unavailable)?;
            }
            let listener =
                UnixListener::bind(&socket_path).map_err(|_| TransportError::Unavailable)?;
            std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))
                .map_err(|_| TransportError::Permission)?;
            listener
                .set_nonblocking(true)
                .map_err(|_| TransportError::Unavailable)?;
            let owner = sample_process(std::process::id()).ok_or(TransportError::Identity)?;
            let descriptor = EndpointDescriptor {
                schema_version: 1,
                collector_epoch: epoch.to_owned(),
                namespace,
                owner: owner.identity,
                owner_uid: owner.user_id,
                socket_path,
            };
            let descriptor_path = root.join("collector.json");
            let pending = root.join("collector.pending");
            if pending.exists() {
                std::fs::remove_file(&pending).map_err(|_| TransportError::Permission)?;
            }
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&pending)
                .map_err(|_| TransportError::Permission)?;
            serde_json::to_writer(&mut file, &descriptor).map_err(|_| TransportError::Protocol)?;
            file.sync_all().map_err(|_| TransportError::Unavailable)?;
            std::fs::rename(&pending, &descriptor_path).map_err(|_| TransportError::Unavailable)?;
            Ok(Self {
                listener,
                descriptor,
                descriptor_path,
                _lock: lock,
            })
        }
        pub fn descriptor_path(&self) -> &Path {
            &self.descriptor_path
        }
        pub fn descriptor(&self) -> &EndpointDescriptor {
            &self.descriptor
        }
        pub fn accept_until(&self, deadline: Instant) -> Result<Incoming, TransportError> {
            loop {
                match self.listener.accept() {
                    Ok((stream, _)) => {
                        let remaining = deadline
                            .saturating_duration_since(Instant::now())
                            .min(CONNECTION_DEADLINE);
                        if remaining.is_zero() {
                            return Err(TransportError::Timeout);
                        }
                        stream
                            .set_read_timeout(Some(remaining))
                            .map_err(|_| TransportError::Unavailable)?;
                        stream
                            .set_write_timeout(Some(remaining))
                            .map_err(|_| TransportError::Unavailable)?;
                        let peer = peer_identity(&stream)?;
                        return Ok(Incoming {
                            stream,
                            peer,
                            deadline: Instant::now() + remaining,
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return Err(TransportError::Timeout);
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => return Err(TransportError::Unavailable),
                }
            }
        }
    }

    impl Drop for CollectorEndpoint {
        fn drop(&mut self) {
            // 仍持有 owner 锁；仅删除本 epoch 的 descriptor。
            if read_descriptor(&self.descriptor_path)
                .ok()
                .is_some_and(|v| v.collector_epoch == self.descriptor.collector_epoch)
            {
                let _ = std::fs::remove_file(&self.descriptor_path);
                let _ = std::fs::remove_file(&self.descriptor.socket_path);
            }
        }
    }

    pub struct Incoming {
        stream: UnixStream,
        pub peer: ProcessSample,
        deadline: Instant,
    }
    impl Incoming {
        pub fn receive(&mut self, epoch: &str) -> Result<WireMessage, TransportError> {
            let mut header = [0; 4];
            read_exact_until(&mut self.stream, &mut header, self.deadline)?;
            let size = u32::from_be_bytes(header) as usize;
            if size == 0 || size > MAX_MESSAGE_BYTES {
                return Err(TransportError::Oversize);
            }
            let mut bytes = vec![0; size];
            read_exact_until(&mut self.stream, &mut bytes, self.deadline)?;
            let message: WireMessage =
                serde_json::from_slice(&bytes).map_err(|_| TransportError::Protocol)?;
            if !valid_message(&message, epoch) {
                return Err(TransportError::Protocol);
            }
            Ok(message)
        }
        /// true 只承诺进入内存队列，绝不代表持久 scope 已绑定。
        pub fn ack(&mut self, accepted: bool) -> Result<(), TransportError> {
            self.stream
                .write_all(&[u8::from(accepted)])
                .map_err(|_| TransportError::Unavailable)
        }
    }

    pub struct Client {
        stream: UnixStream,
        pub descriptor: EndpointDescriptor,
    }
    pub fn connect_verified(path: &Path) -> Result<Client, TransportError> {
        let root = path.parent().ok_or(TransportError::Permission)?;
        private_directory(root)?;
        let root = root
            .canonicalize()
            .map_err(|_| TransportError::Permission)?;
        let descriptor = read_descriptor(path)?;
        if descriptor.schema_version != 1
            || descriptor.namespace != hash_path(&root)
            || descriptor.owner_uid != unsafe { libc::geteuid() }
        {
            return Err(TransportError::Identity);
        }
        private_directory(
            descriptor
                .socket_path
                .parent()
                .ok_or(TransportError::Permission)?,
        )?;
        let stream = UnixStream::connect(&descriptor.socket_path)
            .map_err(|_| TransportError::Unavailable)?;
        stream
            .set_read_timeout(Some(CONNECTION_DEADLINE))
            .map_err(|_| TransportError::Unavailable)?;
        stream
            .set_write_timeout(Some(CONNECTION_DEADLINE))
            .map_err(|_| TransportError::Unavailable)?;
        let peer = peer_identity(&stream)?;
        if peer.identity != descriptor.owner || peer.user_id != descriptor.owner_uid {
            return Err(TransportError::Identity);
        }
        Ok(Client { stream, descriptor })
    }
    impl Client {
        pub fn send(&mut self, message: &WireMessage) -> Result<(), TransportError> {
            let bytes = serde_json::to_vec(message).map_err(|_| TransportError::Protocol)?;
            if bytes.len() > MAX_MESSAGE_BYTES {
                return Err(TransportError::Oversize);
            }
            self.stream
                .write_all(&(bytes.len() as u32).to_be_bytes())
                .and_then(|_| self.stream.write_all(&bytes))
                .map_err(|_| TransportError::Unavailable)
        }
        pub fn receive_ack(&mut self) -> Result<bool, TransportError> {
            let mut ack = [0];
            self.stream
                .read_exact(&mut ack)
                .map_err(|_| TransportError::Unavailable)?;
            Ok(ack[0] == 1)
        }
    }
}

#[cfg(unix)]
pub use unix::*;

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn isolated_socket_requires_same_live_owner_descriptor_and_epoch() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let endpoint = CollectorEndpoint::bind(root.path(), "epoch-a").unwrap();
        let descriptor = endpoint.descriptor().clone();
        assert!(verified_owned_socket_path(&descriptor, root.path(), "epoch-a").is_some());
        assert!(verified_owned_socket_path(&descriptor, root.path(), "epoch-b").is_none());
        let mut wrong_owner = descriptor.clone();
        wrong_owner.owner.pid = wrong_owner.owner.pid.wrapping_add(1);
        assert!(verified_owned_socket_path(&wrong_owner, root.path(), "epoch-a").is_none());
        let mut wrong_uid = descriptor.clone();
        wrong_uid.owner_uid = wrong_uid.owner_uid.wrapping_add(1);
        assert!(verified_owned_socket_path(&wrong_uid, root.path(), "epoch-a").is_none());
        let mut wrong_start = descriptor.clone();
        wrong_start.owner.started_at = wrong_start.owner.started_at.wrapping_add(1);
        assert!(verified_owned_socket_path(&wrong_start, root.path(), "epoch-a").is_none());
        let mut wrong_path = descriptor.clone();
        wrong_path.socket_path = root.path().join("other.sock");
        assert!(verified_owned_socket_path(&wrong_path, root.path(), "epoch-a").is_none());
        std::fs::set_permissions(
            &descriptor.socket_path,
            std::fs::Permissions::from_mode(0o666),
        )
        .unwrap();
        assert!(verified_owned_socket_path(&descriptor, root.path(), "epoch-a").is_none());
    }

    #[test]
    fn trickled_bytes_cannot_renew_the_connection_deadline() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let owner = CollectorEndpoint::bind(root.path(), "epoch-a").unwrap();
        let descriptor: EndpointDescriptor =
            serde_json::from_slice(&std::fs::read(owner.descriptor_path()).unwrap()).unwrap();
        let sending = std::thread::spawn(move || {
            let mut stream =
                std::os::unix::net::UnixStream::connect(descriptor.socket_path).unwrap();
            for byte in [0, 0, 0, 2, b'{', b'}'] {
                if stream.write_all(&[byte]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
        });
        let mut incoming = owner
            .accept_until(Instant::now() + Duration::from_secs(1))
            .unwrap();
        assert!(matches!(
            incoming.receive("epoch-a"),
            Err(TransportError::Timeout)
        ));
        drop(incoming);
        sending.join().unwrap();
    }

    #[test]
    fn descriptor_cannot_substitute_another_server_start_identity() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let owner = CollectorEndpoint::bind(root.path(), "epoch-a").unwrap();
        let mut descriptor: EndpointDescriptor =
            serde_json::from_slice(&std::fs::read(owner.descriptor_path()).unwrap()).unwrap();
        descriptor.owner.started_at += 1;
        std::fs::write(
            owner.descriptor_path(),
            serde_json::to_vec(&descriptor).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            connect_verified(owner.descriptor_path()),
            Err(TransportError::Identity)
        ));
    }

    #[test]
    fn owner_lock_prevents_second_collector_and_drop_removes_endpoint() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let owner = CollectorEndpoint::bind(root.path(), "epoch-a").unwrap();
        assert!(CollectorEndpoint::bind(root.path(), "epoch-b").is_err());
        let descriptor = owner.descriptor_path().to_path_buf();
        assert!(descriptor.exists());
        drop(owner);
        assert!(!descriptor.exists());
    }

    fn event_message(epoch: &str) -> WireMessage {
        WireMessage {
            schema_version: WIRE_SCHEMA_VERSION,
            collector_epoch: epoch.into(),
            installation_id: "install-a".into(),
            consent_revision: 1,
            agent_id: "claude-code".into(),
            adapter_schema: ADAPTER_SCHEMA_V2,
            contract_revision: EVENT_CONTRACT_REVISION,
            event: Some(serde_json::json!({})),
            rejection: None,
        }
    }

    #[test]
    fn real_socket_authenticates_both_process_identities_and_rejects_epoch() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let owner = CollectorEndpoint::bind(root.path(), "epoch-a").unwrap();
        let descriptor = owner.descriptor_path().to_path_buf();
        let child = std::thread::spawn(move || {
            let mut client = connect_verified(&descriptor).unwrap();
            client.send(&event_message("epoch-wrong")).unwrap();
            client.receive_ack().unwrap()
        });
        let mut incoming = owner
            .accept_until(std::time::Instant::now() + std::time::Duration::from_secs(1))
            .unwrap();
        assert_eq!(incoming.peer.identity.pid, std::process::id());
        assert!(incoming.receive("epoch-a").is_err());
        incoming.ack(false).unwrap();
        assert!(!child.join().unwrap());
    }

    #[test]
    fn v1_wire_is_rejected_by_deserialization_and_transport() {
        let v1 = serde_json::json!({
            "schema_version": 1,
            "collector_epoch": "epoch-a",
            "installation_id": "install-a",
            "consent_revision": 1,
            "agent_id": "claude-code",
            "agent_version": "2.1.0",
            "event": {}
        });
        // 旧 v1 形状在反序列化阶段即失败，不进入任何接收路径。
        assert!(serde_json::from_value::<WireMessage>(v1.clone()).is_err());
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let owner = CollectorEndpoint::bind(root.path(), "epoch-a").unwrap();
        let socket = std::fs::read(owner.descriptor_path())
            .map(|bytes| {
                serde_json::from_slice::<EndpointDescriptor>(&bytes)
                    .unwrap()
                    .socket_path
            })
            .unwrap();
        let child = std::thread::spawn(move || {
            let mut stream = std::os::unix::net::UnixStream::connect(socket).unwrap();
            let bytes = serde_json::to_vec(&v1).unwrap();
            stream
                .write_all(&(bytes.len() as u32).to_be_bytes())
                .and_then(|_| stream.write_all(&bytes))
                .unwrap();
            // 保持连接直到 Collector 回 ACK；否则服务端写会因对端关闭而失败。
            let mut ack = [0u8; 1];
            stream.read_exact(&mut ack).unwrap();
            ack[0]
        });
        let mut incoming = owner
            .accept_until(std::time::Instant::now() + std::time::Duration::from_secs(1))
            .unwrap();
        assert!(matches!(
            incoming.receive("epoch-a"),
            Err(TransportError::Protocol)
        ));
        incoming.ack(false).unwrap();
        assert_eq!(child.join().unwrap(), 0);
    }

    #[test]
    fn sender_must_emit_exactly_one_event_or_fixed_rejection() {
        assert!(valid_message(&event_message("epoch-a"), "epoch-a"));
        let rejection_only = WireMessage {
            event: None,
            rejection: Some(WireRejection::NormalizeRejected),
            ..event_message("epoch-a")
        };
        assert!(valid_message(&rejection_only, "epoch-a"));
        let both = WireMessage {
            rejection: Some(WireRejection::NormalizeRejected),
            ..event_message("epoch-a")
        };
        assert!(!valid_message(&both, "epoch-a"));
        let neither = WireMessage {
            event: None,
            rejection: None,
            ..event_message("epoch-a")
        };
        assert!(!valid_message(&neither, "epoch-a"));
        // 拒绝短码是闭集：自由文本原因不能反序列化，也不能构造。
        let mut free_text = serde_json::to_value(rejection_only).unwrap();
        free_text["rejection"] = serde_json::json!("arbitrary reason SECRET");
        assert!(serde_json::from_value::<WireMessage>(free_text).is_err());
    }

    #[test]
    fn downgraded_schema_and_contract_fields_fail_transport_validation() {
        for mutate in [
            (|m: &mut WireMessage| m.schema_version = 1) as fn(&mut WireMessage),
            |m: &mut WireMessage| m.schema_version = WIRE_SCHEMA_VERSION + 1,
            |m: &mut WireMessage| m.adapter_schema = 1,
            |m: &mut WireMessage| m.contract_revision = 0,
            |m: &mut WireMessage| m.agent_id = String::new(),
            |m: &mut WireMessage| m.consent_revision = 0,
        ] {
            let mut message = event_message("epoch-a");
            mutate(&mut message);
            assert!(!valid_message(&message, "epoch-a"));
        }
    }
}
