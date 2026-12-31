//! OS 写许可的共享失效代际。末端核验只能读取原子值，不访问文件或等待锁。

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use memmap2::{MmapOptions, MmapRaw};

use super::{CoordinationError, CoordinationResult};

const MAGIC: [u8; 8] = *b"KAYAGE01";
const VERSION: u64 = 1;
const LOCK_TIMEOUT: Duration = Duration::from_secs(2);

#[repr(C, align(8))]
struct Header {
    magic: [u8; 8],
    version: u64,
    counter: AtomicU64,
    reserved: [u8; 40],
}

const HEADER_LEN: usize = std::mem::size_of::<Header>();
const _: () = assert!(HEADER_LEN == 64 && std::mem::align_of::<Header>() == 8);

enum Storage {
    #[cfg(test)]
    Memory(AtomicU64),
    Shared {
        map: MmapRaw,
        // 持有原 inode；初始化后不 truncate、rename、删除或重建这个控制文件。
        _file: File,
    },
}

pub struct GateEpoch {
    storage: Storage,
    control: parking_lot::RwLock<()>,
    // 同一 `File` 句柄上多读并发时对内核共享文件锁做引用计数：仅 0→1 时加 `LOCK_SH`，
    // 仅 1→0 时 `unlock()`，避免早退读锁在其它读锁仍持有期间提前解除内核共享锁。
    shared_file_lock: parking_lot::Mutex<usize>,
}

pub struct GateEpochControlLock<'a> {
    // 借用确保原 File 与映射至少活到 unlock；不 clone、不重开路径。
    file: &'a File,
    _local: parking_lot::RwLockWriteGuard<'a, ()>,
}

/// 与写端 `GateEpochControlLock` 互斥、与其它只读端并发的共享控制锁。
pub struct GateEpochSharedLock<'a> {
    file: &'a File,
    shared_file_lock: &'a parking_lot::Mutex<usize>,
    _local: parking_lot::RwLockReadGuard<'a, ()>,
}

/// 仅持对应原控制锁才能签出的内存票；不保存路径或业务内容。
#[derive(Clone)]
pub struct GateEpochTicket {
    epoch: Arc<GateEpoch>,
    version: u64,
}

impl std::fmt::Debug for GateEpochTicket {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output
            .debug_struct("GateEpochTicket")
            .finish_non_exhaustive()
    }
}

impl GateEpochTicket {
    pub fn is_current(&self) -> bool {
        !matches!(self.version, 0 | u64::MAX) && self.epoch.current() == self.version
    }

    /// 使用准备阶段已打开的 inode 试取共享控制锁。这里只读映射代次，
    /// 不打开路径、不读取文件内容、不阻塞其它并发读端、也不等待正在写入的进程。
    pub fn try_with_current<T>(&self, step: impl FnOnce() -> T) -> Option<T> {
        let _control = self.epoch.try_lock_control_shared().ok()?;
        self.is_current().then(step)
    }
}

impl Drop for GateEpochControlLock<'_> {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

impl Drop for GateEpochSharedLock<'_> {
    fn drop(&mut self) {
        let mut count = self.shared_file_lock.lock();
        *count = count.saturating_sub(1);
        if *count == 0 {
            let _ = self.file.unlock();
        }
    }
}

impl GateEpoch {
    pub(crate) fn for_store_path(path: &Path) -> CoordinationResult<Arc<Self>> {
        Self::open(path, true)
    }

    /// 独立控制文件由调用方持同inode锁读取/保存，不因只读打开而撤销别的许可。
    pub fn for_control_path(path: &Path) -> CoordinationResult<Arc<Self>> {
        Self::open(path, false)
    }

    fn open(path: &Path, invalidate_on_open: bool) -> CoordinationResult<Arc<Self>> {
        let parent = path
            .parent()
            .ok_or(CoordinationError::CoordinationUnavailable)?;
        let parent_metadata = std::fs::symlink_metadata(parent).map_err(unavailable)?;
        if !parent_metadata.is_dir() || is_link(&parent_metadata) {
            return Err(CoordinationError::InvalidSourceEvent("gate_epoch_parent"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // 只有「owner rwx 可用且 group / other 全空」才原样保留,避免无谓
            // 改动 ~/.kaya 这类共享父目录;其余情况(含 0o600 / 0o500 这类缺
            // owner x、旧实现能自愈的形态)一律收敛到 0o700。st_mode 还带文件
            // 类型与 setgid / sticky 位,先按权限位掩码再比较;收敛方向不会给
            // group / other 放权。
            let mode = parent_metadata.permissions().mode() & 0o777;
            if mode & 0o700 != 0o700 || mode & 0o077 != 0 {
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
                    .map_err(unavailable)?;
            }
        }
        let canonical_parent = parent.canonicalize().map_err(unavailable)?;
        let file_name = path
            .file_name()
            .ok_or(CoordinationError::CoordinationUnavailable)?;
        let path = sidecar_path(&canonical_parent.join(file_name));
        let (file, created) = open_control_file(&path)?;
        let need_exclusive_open = created || invalidate_on_open || {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.metadata()
                    .map(|m| m.permissions().mode() & 0o777 != 0o600)
                    .unwrap_or(true)
            }
            #[cfg(not(unix))]
            {
                false
            }
        };
        if need_exclusive_open {
            lock_file(&file, LOCK_TIMEOUT)?;
        } else {
            lock_file_shared(&file, LOCK_TIMEOUT)?;
        }

        // File 的 drop 在任一错误出口也会释放初始化锁；成功路径显式提前解锁。
        let metadata = file.metadata().map_err(unavailable)?;
        validate_file(&path, &metadata)?;
        #[cfg(unix)]
        if need_exclusive_open {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(unavailable)?;
        }
        if created {
            file.set_len(HEADER_LEN as u64).map_err(unavailable)?;
        } else if metadata.len() != HEADER_LEN as u64 {
            return Err(CoordinationError::StorageCorrupt("gate_epoch_length"));
        }
        let map = MmapOptions::new()
            .len(HEADER_LEN)
            .map_raw(&file)
            .map_err(unavailable)?;
        if !map.as_ptr().cast::<Header>().is_aligned() {
            return Err(CoordinationError::StorageCorrupt("gate_epoch_alignment"));
        }
        let header = map.as_mut_ptr().cast::<Header>();
        if created {
            // SAFETY：仅 create_new 获胜者在持有文件锁时写一次 header；此时尚无
            // 合法映射被交给调用方。固定 64B、页对齐的映射足以容纳 Header。
            unsafe {
                header.write(Header {
                    magic: MAGIC,
                    version: VERSION,
                    counter: AtomicU64::new(1),
                    reserved: [0; 40],
                });
            }
            map.flush().map_err(unavailable)?;
            file.sync_all().map_err(unavailable)?;
        } else {
            // SAFETY：长度、类型、对齐已验证。header 初始化后永不改写；逐字段
            // 读不会把可变的 counter 作为普通字节读取，也不创建映射 slice。
            let valid = unsafe {
                std::ptr::addr_of!((*header).magic).read() == MAGIC
                    && std::ptr::addr_of!((*header).version).read() == VERSION
                    && std::ptr::addr_of!((*header).reserved).read() == [0; 40]
            };
            if !valid {
                return Err(CoordinationError::StorageCorrupt("gate_epoch_header"));
            }
        }
        validate_file(&path, &file.metadata().map_err(unavailable)?)?;
        let epoch = Arc::new(Self {
            storage: Storage::Shared { map, _file: file },
            control: Default::default(),
            shared_file_lock: parking_lot::Mutex::new(0),
        });
        if matches!(epoch.current(), 0 | u64::MAX) {
            return Err(CoordinationError::StorageCorrupt("gate_epoch_exhausted"));
        }
        // 打开另一 WorkStore 即保守撤销旧许可，避免连接恢复沿用旧回执。
        if invalidate_on_open {
            epoch.bump();
        }
        if epoch.current() == u64::MAX {
            return Err(CoordinationError::StorageCorrupt("gate_epoch_exhausted"));
        }
        match &epoch.storage {
            Storage::Shared { _file: file, .. } => file.unlock().map_err(unavailable)?,
            #[cfg(test)]
            Storage::Memory(_) => unreachable!("disk epoch always owns its control file"),
        }
        Ok(epoch)
    }

    /// 同一 File 的独占取锁与释放另受本映射的进程内写锁保护。guard 不自行改变代际。
    pub fn lock_control(&self) -> CoordinationResult<GateEpochControlLock<'_>> {
        self.lock_control_for(LOCK_TIMEOUT)
    }

    /// 中断生产等不可等待路径使用；锁竞争时不确认耐久事实。
    pub fn try_lock_control(&self) -> CoordinationResult<GateEpochControlLock<'_>> {
        self.lock_control_for(Duration::ZERO)
    }

    /// 只读准备路径使用的共享控制锁：与并发读端共享，与写端独占锁互斥。
    pub fn lock_control_shared(&self) -> CoordinationResult<GateEpochSharedLock<'_>> {
        self.lock_control_shared_for(LOCK_TIMEOUT)
    }

    /// 传输首次 poll 等不可等待只读路径使用的共享控制锁。
    pub fn try_lock_control_shared(&self) -> CoordinationResult<GateEpochSharedLock<'_>> {
        self.lock_control_shared_for(Duration::ZERO)
    }

    fn lock_control_for(&self, timeout: Duration) -> CoordinationResult<GateEpochControlLock<'_>> {
        match &self.storage {
            Storage::Shared { _file: file, .. } => {
                let started = Instant::now();
                let local = if timeout.is_zero() {
                    self.control.try_write()
                } else {
                    self.control.try_write_for(timeout)
                }
                .ok_or(CoordinationError::CoordinationUnavailable)?;
                lock_file(file, timeout.saturating_sub(started.elapsed()))?;
                Ok(GateEpochControlLock {
                    file,
                    _local: local,
                })
            }
            #[cfg(test)]
            Storage::Memory(_) => Err(CoordinationError::CoordinationUnavailable),
        }
    }

    fn lock_control_shared_for(
        &self,
        timeout: Duration,
    ) -> CoordinationResult<GateEpochSharedLock<'_>> {
        match &self.storage {
            Storage::Shared { _file: file, .. } => {
                let started = Instant::now();
                let local = if timeout.is_zero() {
                    self.control.try_read()
                } else {
                    self.control.try_read_for(timeout)
                }
                .ok_or(CoordinationError::CoordinationUnavailable)?;
                loop {
                    let mut count = self.shared_file_lock.lock();
                    if *count > 0 {
                        *count += 1;
                        break;
                    }
                    match file.try_lock_shared() {
                        Ok(()) => {
                            *count = 1;
                            break;
                        }
                        Err(std::fs::TryLockError::WouldBlock) if started.elapsed() < timeout => {
                            drop(count);
                            std::thread::sleep(
                                Duration::from_millis(10)
                                    .min(timeout.saturating_sub(started.elapsed())),
                            );
                        }
                        Err(_) => return Err(CoordinationError::CoordinationUnavailable),
                    }
                }
                Ok(GateEpochSharedLock {
                    file,
                    shared_file_lock: &self.shared_file_lock,
                    _local: local,
                })
            }
            #[cfg(test)]
            Storage::Memory(_) => Err(CoordinationError::CoordinationUnavailable),
        }
    }

    /// guard 必须来自本映射的原 File；同路径的另一映射或另一个控制锁均不接受。
    pub fn ticket(
        self: &Arc<Self>,
        guard: &GateEpochControlLock<'_>,
    ) -> CoordinationResult<GateEpochTicket> {
        self.ticket_for_file(guard.file)
    }

    /// 持对应原共享控制锁时签出只读内存票；不与其它只读端互斥。
    pub fn ticket_shared(
        self: &Arc<Self>,
        guard: &GateEpochSharedLock<'_>,
    ) -> CoordinationResult<GateEpochTicket> {
        self.ticket_for_file(guard.file)
    }

    fn ticket_for_file(self: &Arc<Self>, guard_file: &File) -> CoordinationResult<GateEpochTicket> {
        let owns_guard = match &self.storage {
            Storage::Shared { _file: file, .. } => std::ptr::eq(file, guard_file),
            #[cfg(test)]
            Storage::Memory(_) => false,
        };
        let version = self.current();
        if !owns_guard || matches!(version, 0 | u64::MAX) {
            return Err(CoordinationError::CoordinationUnavailable);
        }
        Ok(GateEpochTicket {
            epoch: self.clone(),
            version,
        })
    }

    #[cfg(test)]
    pub(crate) fn memory() -> Arc<Self> {
        Arc::new(Self {
            storage: Storage::Memory(AtomicU64::new(1)),
            control: Default::default(),
            shared_file_lock: parking_lot::Mutex::new(0),
        })
    }

    pub(crate) fn current(&self) -> u64 {
        self.counter().load(Ordering::SeqCst)
    }

    pub fn bump(&self) {
        self.bump_value();
    }

    /// 返回本次原子失效后的精确代际；控制文件写者可把它与耐久限制一起记账。
    pub(crate) fn bump_value(&self) -> u64 {
        self.counter()
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
                Some(if value == 0 {
                    u64::MAX
                } else {
                    value.saturating_add(1)
                })
            })
            .map(|previous| {
                if previous == 0 {
                    u64::MAX
                } else {
                    previous.saturating_add(1)
                }
            })
            .unwrap_or(u64::MAX)
    }

    fn counter(&self) -> &AtomicU64 {
        match &self.storage {
            #[cfg(test)]
            Storage::Memory(counter) => counter,
            Storage::Shared { map, .. } => {
                // SAFETY：映射由本对象持有，Arc 让所有许可读期间映射始终存活。
                // map_raw 不产生 &[u8]/&mut [u8] 别名；仅为已对齐且初始化过的
                // AtomicU64 建共享引用。所有进程对该字段的后续访问均为原子操作。
                // 控制文件 0600、目录 0700、拒绝链接；生产 writer 不改变其长度
                // 和 inode。外部直接篡改控制文件不属于支持的生产写入口。
                unsafe { &*std::ptr::addr_of!((*map.as_ptr().cast::<Header>()).counter) }
            }
        }
    }
}

fn unavailable(_: std::io::Error) -> CoordinationError {
    CoordinationError::CoordinationUnavailable
}

fn sidecar_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".gate-epoch");
    PathBuf::from(name)
}

fn open_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT：打开链接本身，由后续 metadata 拒绝。
        options.custom_flags(0x0020_0000);
    }
    options
}

fn open_control_file(path: &Path) -> CoordinationResult<(File, bool)> {
    let (file, created) = match open_options().create_new(true).open(path) {
        Ok(file) => (file, true),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            (open_options().open(path).map_err(unavailable)?, false)
        }
        Err(error) => return Err(unavailable(error)),
    };
    Ok((file, created))
}

fn is_link(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT，包括 junction，不能借普通 file_type 放行。
        metadata.file_attributes() & 0x0400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn validate_file(path: &Path, opened: &std::fs::Metadata) -> CoordinationResult<()> {
    let named = std::fs::symlink_metadata(path).map_err(unavailable)?;
    if !opened.is_file() || !named.is_file() || is_link(opened) || is_link(&named) {
        return Err(CoordinationError::InvalidSourceEvent("gate_epoch_file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // 拒绝别名硬链接，并确认校验路径与打开 inode 一致。
        if opened.nlink() != 1 || opened.dev() != named.dev() || opened.ino() != named.ino() {
            return Err(CoordinationError::InvalidSourceEvent(
                "gate_epoch_file_identity",
            ));
        }
    }
    Ok(())
}

fn lock_file(file: &File, timeout: Duration) -> CoordinationResult<()> {
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) if started.elapsed() < timeout => {
                std::thread::sleep(
                    Duration::from_millis(10).min(timeout.saturating_sub(started.elapsed())),
                );
            }
            Err(_) => return Err(CoordinationError::CoordinationUnavailable),
        }
    }
}

fn lock_file_shared(file: &File, timeout: Duration) -> CoordinationResult<()> {
    let started = Instant::now();
    loop {
        match file.try_lock_shared() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) if started.elapsed() < timeout => {
                std::thread::sleep(
                    Duration::from_millis(10).min(timeout.saturating_sub(started.elapsed())),
                );
            }
            Err(_) => return Err(CoordinationError::CoordinationUnavailable),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticket_requires_the_original_control_guard_and_tracks_shared_bumps() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("model-library.json");
        let first = GateEpoch::for_control_path(&path).unwrap();
        let second = GateEpoch::for_control_path(&path).unwrap();
        let guard = first.lock_control().unwrap();
        let ticket = first.ticket(&guard).unwrap();
        assert!(ticket.is_current());
        assert!(second.ticket(&guard).is_err());
        drop(guard);
        let guard = second.lock_control().unwrap();
        second.bump();
        assert!(!ticket.is_current());
        assert!(second.ticket(&guard).unwrap().is_current());
        second.counter().store(u64::MAX, Ordering::SeqCst);
        assert!(second.ticket(&guard).is_err());
    }

    #[test]
    fn ticket_is_atomic_even_while_another_mapping_holds_the_control_lock() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("model-library.json");
        let first = GateEpoch::for_control_path(&path).unwrap();
        let second = GateEpoch::for_control_path(&path).unwrap();
        let guard = first.lock_control().unwrap();
        let ticket = first.ticket(&guard).unwrap();
        drop(guard);
        let _guard = second.lock_control().unwrap();
        assert!(ticket.is_current());
        second.bump();
        assert!(!ticket.is_current());
    }

    #[test]
    fn stable_read_then_bump_invalidates_previous_value() {
        let epoch = GateEpoch::memory();
        let before = epoch.current();
        assert_ne!(before, 0);
        assert_ne!(before, u64::MAX);
        assert_eq!(epoch.current(), before);
        epoch.bump();
        assert!(epoch.current() > before);
    }

    #[test]
    fn independent_store_mappings_share_monotonic_counter() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("work.sqlite3");
        let first = GateEpoch::for_store_path(&path).unwrap();
        let before_open = first.current();
        let second = GateEpoch::for_store_path(&path).unwrap();
        assert!(first.current() > before_open);
        assert_eq!(first.current(), second.current());
        let before_write = first.current();
        second.bump();
        assert!(first.current() > before_write);
        assert_eq!(first.current(), second.current());
    }

    #[test]
    fn repeated_control_open_preserves_the_current_counter() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("peers.json");
        let first = GateEpoch::for_control_path(&path).unwrap();
        assert_eq!(first.current(), 1);
        first.bump();
        first.bump();
        let before = first.current();
        let second = GateEpoch::for_control_path(&path).unwrap();
        assert_eq!(second.current(), before);
        assert_eq!(first.current(), before);
        drop(second);
        let reopened = GateEpoch::for_control_path(&path).unwrap();
        assert_eq!(reopened.current(), before);
        reopened.bump();
        assert_eq!(first.current(), before + 1);
        // WorkStore 的既有语义继续保守撤销，而非被 control 入口一并改掉。
        let store = GateEpoch::for_store_path(&path).unwrap();
        assert_eq!(store.current(), before + 2);
        assert_eq!(first.current(), before + 2);
    }

    #[test]
    fn control_open_never_resets_an_exhausted_or_invalid_counter() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("peers.json");
        let first = GateEpoch::for_control_path(&path).unwrap();
        first.counter().store(u64::MAX - 1, Ordering::SeqCst);
        let second = GateEpoch::for_control_path(&path).unwrap();
        assert_eq!(first.current(), u64::MAX - 1);
        assert_eq!(second.current(), u64::MAX - 1);
        first.bump();
        assert!(GateEpoch::for_control_path(&path).is_err());
        assert_eq!(first.current(), u64::MAX);
        first.counter().store(0, Ordering::SeqCst);
        assert!(GateEpoch::for_control_path(&path).is_err());
        assert_eq!(first.current(), 0);
    }

    #[test]
    fn control_guard_releases_the_same_file_lock_for_another_mapping() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("peers.json");
        let first = GateEpoch::for_control_path(&path).unwrap();
        let second = GateEpoch::for_control_path(&path).unwrap();
        let Storage::Shared {
            _file: first_file, ..
        } = &first.storage
        else {
            unreachable!();
        };
        let Storage::Shared {
            _file: second_file, ..
        } = &second.storage
        else {
            unreachable!();
        };
        let before = first.current();
        let first_guard = first.lock_control().unwrap();
        assert!(std::ptr::eq(first_guard.file, first_file));
        assert!(matches!(
            second_file.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        // 原子尾部在控制锁持有期间仍可读写，也不会由 guard 暗中 bump。
        assert_eq!(second.current(), before);
        first.bump();
        assert_eq!(second.current(), before + 1);
        drop(first_guard);
        let second_guard = second.lock_control().unwrap();
        assert!(std::ptr::eq(second_guard.file, second_file));
        assert!(matches!(
            first_file.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(second_guard);
        drop(first.lock_control().unwrap());
        assert_eq!(first.current(), before + 1);
    }

    #[test]
    fn exhausted_or_invalid_counter_never_wraps_to_a_valid_value() {
        let epoch = GateEpoch::memory();
        epoch.counter().store(u64::MAX - 1, Ordering::SeqCst);
        epoch.bump();
        assert_eq!(epoch.current(), u64::MAX);
        epoch.bump();
        assert_eq!(epoch.current(), u64::MAX);
        epoch.counter().store(0, Ordering::SeqCst);
        epoch.bump();
        assert_eq!(epoch.current(), u64::MAX);
    }

    #[test]
    fn exhausted_shared_counter_is_rejected_without_reset() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("work.sqlite3");
        let epoch = GateEpoch::for_store_path(&path).unwrap();
        epoch.counter().store(u64::MAX - 1, Ordering::SeqCst);
        assert!(GateEpoch::for_store_path(&path).is_err());
        assert_eq!(epoch.current(), u64::MAX);
        assert!(GateEpoch::for_store_path(&path).is_err());
        assert_eq!(epoch.current(), u64::MAX);
    }

    #[test]
    fn invalid_existing_header_and_length_are_not_reinitialized() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("work.sqlite3");
        let sidecar = sidecar_path(&path);
        for bytes in [Vec::new(), vec![0; HEADER_LEN], vec![b'x'; HEADER_LEN + 1]] {
            std::fs::write(&sidecar, &bytes).unwrap();
            assert!(GateEpoch::for_store_path(&path).is_err());
            assert!(GateEpoch::for_control_path(&path).is_err());
            assert_eq!(std::fs::read(&sidecar).unwrap(), bytes);
        }
    }

    #[test]
    fn reads_and_bumps_do_not_wait_for_the_initialization_file_lock() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("work.sqlite3");
        let epoch = GateEpoch::for_store_path(&path).unwrap();
        let file = open_options().open(sidecar_path(&path)).unwrap();
        file.try_lock().unwrap();
        let before = epoch.current();
        let (send, receive) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            epoch.bump();
            send.send(epoch.current()).unwrap();
        });
        assert_eq!(
            receive.recv_timeout(Duration::from_secs(1)).unwrap(),
            before + 1
        );
        file.unlock().unwrap();
        reader.join().unwrap();
    }

    #[test]
    fn initialization_lock_wait_has_a_deadline() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("work.sqlite3");
        let _epoch = GateEpoch::for_store_path(&path).unwrap();
        let first = open_options().open(sidecar_path(&path)).unwrap();
        let second = open_options().open(sidecar_path(&path)).unwrap();
        first.try_lock().unwrap();
        assert!(lock_file(&second, Duration::from_millis(20)).is_err());
        first.unlock().unwrap();
        lock_file(&second, Duration::from_millis(20)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn reopening_preserves_inode_and_private_permissions() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("work.sqlite3");
        let sidecar = sidecar_path(&path);
        let epoch = GateEpoch::for_store_path(&path).unwrap();
        let before = epoch.current();
        let inode = std::fs::metadata(&sidecar).unwrap().ino();
        drop(epoch);
        std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let reopened = GateEpoch::for_store_path(&path).unwrap();
        let metadata = std::fs::metadata(&sidecar).unwrap();
        assert!(reopened.current() > before);
        assert_eq!(metadata.ino(), inode);
        assert_eq!(metadata.len(), HEADER_LEN as u64);
        assert_eq!(metadata.mode() & 0o777, 0o600);
        assert_eq!(
            std::fs::metadata(temp.path()).unwrap().mode() & 0o777,
            0o700
        );
    }

    #[cfg(unix)]
    #[test]
    fn parent_permissions_converge_to_private_unless_already_usable() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let temp = tempfile::tempdir().unwrap();
        // 比 0o700 宽(组 / 其它可访问)→ 收紧到 0o700,绝不放权。
        let wide = temp.path().join("wide");
        std::fs::create_dir(&wide).unwrap();
        std::fs::set_permissions(&wide, std::fs::Permissions::from_mode(0o750)).unwrap();
        GateEpoch::for_store_path(&wide.join("work.sqlite3")).unwrap();
        assert_eq!(std::fs::metadata(&wide).unwrap().mode() & 0o777, 0o700);
        // 已经私有且 owner rwx 可用 → 原样保留,避免无谓改动 ~/.kaya 这类
        // 共享父目录。
        let private = temp.path().join("private");
        std::fs::create_dir(&private).unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700)).unwrap();
        GateEpoch::for_store_path(&private.join("work.sqlite3")).unwrap();
        assert_eq!(std::fs::metadata(&private).unwrap().mode() & 0o777, 0o700);
        // 私有但缺 owner x(0o600)/ 只有 owner wx(0o300):旧实现会把它们
        // 自愈到 0o700,不能因为「组 / 其它位为空」就跳过并让 sidecar
        // 创建 EACCES。
        for (name, mode) in [("no-exec", 0o600), ("owner-exec-only", 0o300)] {
            let dir = temp.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
            GateEpoch::for_store_path(&dir.join("work.sqlite3")).unwrap();
            assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_sidecar_and_parent_are_rejected_without_touching_target() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("original.sqlite3");
        let epoch = GateEpoch::for_store_path(&original).unwrap();
        let before = epoch.current();
        let other = temp.path().join("other.sqlite3");
        symlink(sidecar_path(&original), sidecar_path(&other)).unwrap();
        assert!(GateEpoch::for_store_path(&other).is_err());
        assert_eq!(epoch.current(), before);
        let parent_alias = temp.path().join("parent-alias");
        symlink(temp.path(), &parent_alias).unwrap();
        assert!(GateEpoch::for_store_path(&parent_alias.join("original.sqlite3")).is_err());
        assert_eq!(epoch.current(), before);
    }

    #[cfg(unix)]
    #[test]
    fn hardlink_sidecar_is_rejected_without_bumping_the_original() {
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("original.sqlite3");
        let epoch = GateEpoch::for_store_path(&original).unwrap();
        let before = epoch.current();
        let other = temp.path().join("other.sqlite3");
        std::fs::hard_link(sidecar_path(&original), sidecar_path(&other)).unwrap();
        assert!(GateEpoch::for_store_path(&other).is_err());
        assert_eq!(epoch.current(), before);
    }

    #[test]
    fn child_process_bump_is_visible_to_an_existing_mapping() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("work.sqlite3");
        let epoch = GateEpoch::for_store_path(&path).unwrap();
        let before = epoch.current();
        // libtest 的名称不含 crate 名，module_path! 包含，需去掉第一段。
        let module = module_path!().split_once("::").unwrap().1;
        let helper = format!("{module}::gate_epoch_child_process_bump");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &helper, "--nocapture"])
            .env("KAYA_GATE_EPOCH_TEST_CHILD_PATH", &path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(epoch.current(), before + 2);
    }

    #[test]
    fn shared_control_locks_allow_concurrent_readers_and_keep_writers_fenced_until_last_drop() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("model-library.json");
        let first = GateEpoch::for_control_path(&path).unwrap();
        let second = GateEpoch::for_control_path(&path).unwrap();

        let r1 = first.lock_control_shared().unwrap();
        let ticket = first.ticket_shared(&r1).unwrap();
        assert!(second.ticket_shared(&r1).is_err());

        // 同一映射与独立映射均可并发取共享锁，且写端独占锁必须失败。
        let r2 = first.try_lock_control_shared().unwrap();
        let r_other = second.try_lock_control_shared().unwrap();
        assert!(first.try_lock_control().is_err());
        assert!(second.try_lock_control().is_err());
        assert!(ticket.try_with_current(|| true).unwrap_or(false));

        // 交错释放：先释放 r1 与 r_other，r2 仍持有时跨映射独占锁仍被阻挡。
        drop(r1);
        drop(r_other);
        assert!(second.try_lock_control().is_err());
        drop(r2);

        // 最后一个共享锁释放后，写端独占锁恢复可用；持写锁期间读端 try_with_current 必须拒绝。
        let w = second.try_lock_control().unwrap();
        assert!(ticket.try_with_current(|| true).is_none());
        second.bump();
        drop(w);
        assert!(ticket.try_with_current(|| true).is_none());
    }

    #[test]
    fn gate_epoch_child_process_bump() {
        let Some(path) = std::env::var_os("KAYA_GATE_EPOCH_TEST_CHILD_PATH") else {
            return;
        };
        let epoch = GateEpoch::for_store_path(Path::new(&path)).unwrap();
        epoch.bump();
    }
}
