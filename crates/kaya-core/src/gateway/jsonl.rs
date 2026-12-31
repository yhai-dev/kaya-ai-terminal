//! 网关本地 JSONL 文件的物理行读写。调用方持各日志的写锁。

use serde::{de::DeserializeOwned, Serialize};
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// 只收紧真实叶目录，避免 chmod 符号链接的目标。祖先链接仍可使用。
#[cfg(unix)]
fn open_write_dir(dir: &Path) -> io::Result<cap_std::fs::Dir> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    // 去掉尾部斜杠和 `.`，确保 O_NOFOLLOW 检查的是实际叶组件。
    let dir: std::path::PathBuf = dir.components().collect();
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700).create(&dir)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&dir)?;
    let metadata = file.metadata()?;
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "gateway path is not a directory",
        ));
    }
    if metadata.permissions().mode() & 0o777 != 0o700 {
        file.set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    Ok(cap_std::fs::Dir::from_std_file(file))
}

/// 一次日志操作共享目录能力；缓存保留目录锚以阻止 inode 复用。
#[derive(Clone, Debug)]
pub(super) struct DirectoryIdentity {
    #[cfg(unix)]
    dir: std::sync::Arc<cap_std::fs::Dir>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(windows)]
    key: String,
    #[cfg(windows)]
    _anchor: std::sync::Arc<File>,
}

impl DirectoryIdentity {
    pub(super) fn same_as(&self, other: &Self) -> bool {
        #[cfg(unix)]
        {
            self.dev == other.dev && self.ino == other.ino
        }
        #[cfg(windows)]
        {
            self.key == other.key
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = other;
            true
        }
    }
}

/// 文件句柄保持 inode / 文件索引存活；长度及修改时间用于识别原位修改。
#[derive(Clone, Debug)]
pub(super) struct FileStamp {
    id: String,
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    changed: (i64, i64),
    #[cfg(windows)]
    changed: i64,
    _anchor: std::sync::Arc<File>,
}

impl FileStamp {
    fn from_file(file: File) -> io::Result<Self> {
        let meta = validate_log_file(&file)?;
        Self::from_validated(file, meta)
    }

    fn from_validated(file: File, meta: fs::Metadata) -> io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            #[cfg(unix)]
            id: format!("{}:{}", meta.dev(), meta.ino()),
            #[cfg(not(unix))]
            id: crate::usage_stats::event_file_id(&file)?,
            len: meta.len(),
            modified: meta.modified().ok(),
            #[cfg(unix)]
            changed: (meta.ctime(), meta.ctime_nsec()),
            #[cfg(windows)]
            changed: windows_change_time(&file)?,
            _anchor: std::sync::Arc::new(file),
        })
    }

    pub(super) fn same_as(&self, other: &Self) -> bool {
        self.id == other.id
            && self.len == other.len
            && self.modified == other.modified
            && self.same_change_time(other)
    }

    fn same_change_time(&self, other: &Self) -> bool {
        #[cfg(unix)]
        {
            self.changed == other.changed
        }
        #[cfg(windows)]
        {
            self.changed == other.changed
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = other;
            true
        }
    }
}

#[cfg(windows)]
fn windows_change_time(file: &File) -> io::Result<i64> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileBasicInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO,
    };
    let mut info = std::mem::MaybeUninit::<FILE_BASIC_INFO>::uninit();
    // SAFETY: 句柄有效，缓冲区大小与所请求的结构一致。
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as _,
            FileBasicInfo,
            info.as_mut_ptr().cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: 系统调用成功后结构已完整初始化。
    Ok(unsafe { info.assume_init() }.ChangeTime)
}

#[derive(Debug)]
pub(super) struct BoundLog {
    #[cfg(any(unix, windows))]
    identity: DirectoryIdentity,
    #[cfg(unix)]
    name: std::ffi::OsString,
    #[cfg(not(unix))]
    path: std::path::PathBuf,
}

impl BoundLog {
    pub(super) fn open(dir: &Path, name: &str, write: bool) -> io::Result<Option<Self>> {
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt;
            use std::os::unix::fs::OpenOptionsExt;
            let handle = if write {
                open_write_dir(dir)?
            } else {
                let dir: std::path::PathBuf = dir.components().collect();
                let file = match OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(dir)
                {
                    Ok(file) => file,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                    Err(error) => return Err(error),
                };
                cap_std::fs::Dir::from_std_file(file)
            };
            let meta = handle.dir_metadata()?;
            let identity = DirectoryIdentity {
                dev: meta.dev(),
                ino: meta.ino(),
                dir: std::sync::Arc::new(handle),
            };
            Ok(Some(Self {
                identity,
                name: name.into(),
            }))
        }
        #[cfg(not(unix))]
        {
            if write {
                crate::data_root::create_dir_all_0700(dir).map_err(io::Error::other)?;
            }
            #[cfg(windows)]
            let identity = {
                use std::os::windows::fs::OpenOptionsExt;
                use windows_sys::Win32::Storage::FileSystem::{
                    FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
                };
                // Windows 文件操作仍按路径执行。保活目录句柄只用于辨认缓存代次，
                // 不改变此平台对祖先目录和网关目录链接的路径解析。
                let anchor = match OpenOptions::new()
                    .access_mode(FILE_READ_ATTRIBUTES)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                    .open(dir)
                {
                    Ok(file) => file,
                    Err(error) if !write && error.kind() == io::ErrorKind::NotFound => {
                        return Ok(None)
                    }
                    Err(error) => return Err(error),
                };
                if !anchor.metadata()?.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "gateway path is not a directory",
                    ));
                }
                DirectoryIdentity {
                    key: crate::usage_stats::event_file_id(&anchor)?,
                    _anchor: std::sync::Arc::new(anchor),
                }
            };
            Ok(Some(Self {
                path: dir.join(name),
                #[cfg(windows)]
                identity,
            }))
        }
    }

    pub(super) fn identity(&self) -> DirectoryIdentity {
        #[cfg(any(unix, windows))]
        {
            self.identity.clone()
        }
        #[cfg(not(any(unix, windows)))]
        {
            DirectoryIdentity {}
        }
    }

    fn open_read(&self) -> io::Result<(File, fs::Metadata)> {
        #[cfg(unix)]
        {
            let file = open_log_at(&self.identity.dir, &self.name, libc::O_RDONLY)?;
            let metadata = validate_log_file(&file)?;
            Ok((file, metadata))
        }
        #[cfg(not(unix))]
        {
            open_log_read(&self.path)
        }
    }

    /// 读取固定目录下经校验的文件身份；不存在时不产生缓存锚。
    pub(super) fn file_stamp(&self) -> io::Result<Option<FileStamp>> {
        match self.open_read() {
            Ok((file, metadata)) => Ok(Some(FileStamp::from_validated(file, metadata)?)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// 只在实际写入句柄与计数时相同、且写后路径仍指向同一状态时回填缓存。
    pub(super) fn append_records_checked<T: Serialize>(
        &self,
        records: &[T],
        expected: Option<&FileStamp>,
    ) -> io::Result<Option<FileStamp>> {
        #[cfg(unix)]
        let mut file = open_log_at(
            &self.identity.dir,
            &self.name,
            libc::O_RDWR
                | libc::O_APPEND
                | if expected.is_none() {
                    libc::O_CREAT | libc::O_EXCL
                } else {
                    0
                },
        )?;
        #[cfg(not(unix))]
        let mut file = {
            let mut opts = OpenOptions::new();
            opts.read(true).append(true).create_new(expected.is_none());
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                opts.custom_flags(
                    windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
                );
            }
            opts.open(&self.path)?
        };
        let before = FileStamp::from_file(file.try_clone()?)?;
        if expected.is_some_and(|expected| !before.same_as(expected)) {
            return Err(io::Error::other("gateway log changed during quota check"));
        }
        #[cfg(not(windows))]
        let anchor = file.try_clone()?;
        let extra = append_opened(&mut file, records)?;
        #[cfg(not(windows))]
        {
            let after = FileStamp::from_file(anchor)?;
            let current = self.file_stamp()?;
            Ok(current
                .filter(|current| {
                    after.same_as(current) && after.len == before.len.saturating_add(extra)
                })
                .map(|_| after))
        }
        #[cfg(windows)]
        {
            // Windows 最后写入时间可能要等全部写句柄关闭才稳定；先从
            // 实际写句柄取身份与长度，再释放包括 before 锚在内的写句柄，
            // 最后以经校验的只读路径句柄取得可缓存的时间戳。
            let actual_id = crate::usage_stats::event_file_id(&file)?;
            let actual_len = validate_log_file(&file)?.len();
            let expected_len = before.len.saturating_add(extra);
            drop(file);
            drop(before);
            let current = self.file_stamp()?;
            Ok(current.filter(|current| {
                current.id == actual_id && current.len == actual_len && actual_len == expected_len
            }))
        }
    }

    pub(super) fn append_records<T: Serialize>(&self, records: &[T]) -> io::Result<()> {
        #[cfg(unix)]
        {
            let mut file = open_log_at(
                &self.identity.dir,
                &self.name,
                libc::O_RDWR | libc::O_CREAT | libc::O_APPEND,
            )?;
            append_opened(&mut file, records).map(|_| ())
        }
        #[cfg(not(unix))]
        {
            append_records(&self.path, records)
        }
    }

    pub(super) fn rewrite_with(
        &self,
        write: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>,
    ) -> io::Result<()> {
        #[cfg(unix)]
        {
            rewrite_in_dir(&self.identity.dir, &self.name, write)
        }
        #[cfg(not(unix))]
        {
            rewrite_with(&self.path, write)
        }
    }

    pub(super) fn file_len(&self) -> io::Result<u64> {
        match self.open_read() {
            Ok((_, metadata)) => Ok(metadata.len()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(0),
            Err(error) => Err(error),
        }
    }

    pub(super) fn file_and_lines_fit(&self, extra: usize, limit: usize) -> io::Result<bool> {
        file_and_lines_fit_opened(self.open_read(), extra, limit)
    }

    pub(super) fn scan_lines_bounded(
        &self,
        limit: usize,
        mut visit: impl FnMut(&str),
    ) -> io::Result<()> {
        scan_opened(self.open_read(), limit, |line| {
            visit(line);
            Ok(())
        })
    }

    pub(super) fn clear(&self) -> io::Result<()> {
        self.remove_rewrite_temps()?;
        self.rewrite_with(|_| Ok(()))
    }

    pub(super) fn sibling(&self, name: &str) -> io::Result<Self> {
        #[cfg(unix)]
        {
            Ok(Self {
                identity: self.identity.clone(),
                name: name.into(),
            })
        }
        #[cfg(windows)]
        {
            Ok(Self {
                identity: self.identity.clone(),
                path: self.path.with_file_name(name),
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            Ok(Self {
                path: self.path.with_file_name(name),
            })
        }
    }

    pub(super) fn remove_rewrite_temps(&self) -> io::Result<()> {
        #[cfg(unix)]
        {
            let name = self.name.to_str().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid gateway log path")
            })?;
            let prefix = format!("{name}.");
            let mut temps = Vec::new();
            for entry in self.identity.dir.entries()? {
                let entry = entry?;
                let filename = entry.file_name();
                let Some(suffix) = filename.to_str().and_then(|n| n.strip_prefix(&prefix)) else {
                    continue;
                };
                if suffix != "tmp" && !is_unique_rewrite_temp_suffix(suffix) {
                    continue;
                }
                if !entry.file_type()?.is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "gateway log temporary path is not a regular file",
                    ));
                }
                temps.push(filename);
            }
            for name in temps {
                self.identity.dir.remove_file(name)?;
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            remove_rewrite_temps(&self.path)
        }
    }
}

#[cfg(unix)]
fn open_log_at(
    dir: &cap_std::fs::Dir,
    name: &std::ffi::OsStr,
    flags: libc::c_int,
) -> io::Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid gateway log path"))?;
    // name 是固定日志叶名，目录句柄保持存活；NOFOLLOW 拒绝最终链接。
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // openat 返回的新 fd 由 File 独占并负责关闭。
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// 打开日志自身而非最终符号链接；祖先链接仍按系统路径规则解析。
/// 非阻塞打开与句柄类型检查也避免 FIFO 等特殊文件卡住日志线程。
#[cfg(any(test, not(unix)))]
fn open_log_read(path: &Path) -> io::Result<(File, fs::Metadata)> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = opts.open(path)?;
    let metadata = validate_log_file(&file)?;
    Ok((file, metadata))
}

fn validate_log_file(file: &File) -> io::Result<fs::Metadata> {
    let metadata = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "gateway log is a reparse point",
            ));
        }
    }
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "gateway log is not a regular file",
        ));
    }
    Ok(metadata)
}

/// 跳过无法放进调用方字节配额的整行，继续读取后面的完整行。
#[cfg(test)]
fn scan_lines_bounded(
    path: &Path,
    max_line_bytes: usize,
    mut visit: impl FnMut(&str),
) -> io::Result<()> {
    scan_lines(path, max_line_bytes, |line| {
        visit(line);
        Ok(())
    })
}

#[cfg(test)]
fn scan_lines(
    path: &Path,
    max_line_bytes: usize,
    visit: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<()> {
    scan_opened(open_log_read(path), max_line_bytes, visit)
}

fn scan_opened(
    opened: io::Result<(File, fs::Metadata)>,
    max_line_bytes: usize,
    mut visit: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<()> {
    let file = match opened {
        Ok((file, _)) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let mut reader = BufReader::new(file);
    let mut bytes = Vec::new();
    loop {
        let count = reader
            .by_ref()
            .take(max_line_bytes.saturating_add(1) as u64)
            .read_until(b'\n', &mut bytes)?;
        if count == 0 {
            return Ok(());
        }
        let terminated = bytes.ends_with(b"\n");
        if count <= max_line_bytes {
            let line = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if let Ok(line) = std::str::from_utf8(line) {
                visit(line)?;
            }
        } else if !terminated {
            reader.skip_until(b'\n')?;
        }
        bytes.clear();
    }
}

/// 请求与兼容性事件文件分别限制物理字节；目录名、格式与时间窗不变。
pub(super) const EVENT_LOG_MAX_BYTES: usize = 32 * 1024 * 1024;
const EVENT_LOG_RECLAIM_BYTES: usize = 4 * 1024 * 1024;

/// 旧文件可能已经超限。查询只投影最近、仍可见的记录，内存与磁盘上的
/// 历史文件长度无关，非 owner 的读取者不改写盘面。
pub(super) fn read_event_records<T: DeserializeOwned>(
    path: &BoundLog,
    max_events: u64,
    keep: impl FnMut(&T) -> bool,
) -> io::Result<Vec<T>> {
    let (recent, _) = recent_records(path, max_events, EVENT_LOG_MAX_BYTES, keep, |line, _| {
        Ok(line.len() + 1)
    })?;
    Ok(recent.into_iter().map(|(record, _)| record).collect())
}

fn recent_records<T: DeserializeOwned>(
    path: &BoundLog,
    max_events: u64,
    max_bytes: usize,
    mut keep: impl FnMut(&T) -> bool,
    size: impl Fn(&str, &T) -> io::Result<usize>,
) -> io::Result<(VecDeque<(T, usize)>, usize)> {
    let mut recent = VecDeque::new();
    let mut bytes = 0;
    if max_events != 0 {
        scan_opened(path.open_read(), EVENT_LOG_MAX_BYTES, |line| {
            let Ok(record) = serde_json::from_str::<T>(line) else {
                return Ok(());
            };
            if keep(&record) {
                let size = size(line, &record)?;
                if size <= max_bytes {
                    while recent.len() as u64 >= max_events || bytes + size > max_bytes {
                        let (_, discarded_bytes) = recent.pop_front().expect("超额配额含旧记录");
                        bytes -= discarded_bytes;
                    }
                    recent.push_back((record, size));
                    bytes += size;
                }
            }
            Ok(())
        })?;
    }
    Ok((recent, bytes))
}

/// 已验证句柄足以完成字节配额预检，无需重新打开路径。
pub(super) fn stamped_file_and_lines_fit(
    stamp: Option<&FileStamp>,
    extra: usize,
    limit: usize,
) -> io::Result<bool> {
    let Some(stamp) = stamp else {
        return Ok(extra <= limit);
    };
    let total = stamp.len.saturating_add(extra as u64);
    if total != limit as u64 || stamp.len == 0 {
        return Ok(total <= limit as u64);
    }
    let mut file = stamp._anchor.try_clone()?;
    file.seek(SeekFrom::End(-1))?;
    let mut tail = [0];
    file.read_exact(&mut tail)?;
    Ok(tail[0] == b'\n')
}

pub(super) fn same_optional_stamp(a: Option<&FileStamp>, b: Option<&FileStamp>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.same_as(b),
        (None, None) => true,
        _ => false,
    }
}

/// 调用方持写锁并负责缓存失效。需要腾位时，保留项与新行同一次原子
/// 替换落盘，避免写入失败时只完成了淘汰。
pub(super) fn append_event_record<T: DeserializeOwned + Serialize>(
    path: &BoundLog,
    record: &T,
    cached_count: Option<(u64, FileStamp)>,
    max_events: u64,
    evict_batch: u64,
    keep: impl FnMut(&T) -> bool,
) -> io::Result<(u64, Option<FileStamp>)> {
    let initial = path.file_stamp()?;
    let incoming_bytes = encoded_line_len(record)?;
    if incoming_bytes > EVENT_LOG_MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "gateway event exceeds the JSONL byte limit",
        ));
    }
    let byte_pressure =
        !stamped_file_and_lines_fit(initial.as_ref(), incoming_bytes, EVENT_LOG_MAX_BYTES)?;
    if !byte_pressure {
        let count = match cached_count {
            Some((count, stamp))
                if initial
                    .as_ref()
                    .is_some_and(|current| current.same_as(&stamp)) =>
            {
                count
            }
            _ => {
                let mut count = 0;
                scan_opened(path.open_read(), EVENT_LOG_MAX_BYTES, |line| {
                    if serde_json::from_str::<T>(line).is_ok() {
                        count += 1;
                    }
                    Ok(())
                })?;
                count
            }
        };
        let after_read = path.file_stamp()?;
        if !same_optional_stamp(initial.as_ref(), after_read.as_ref()) {
            return Err(io::Error::other("gateway log changed during quota read"));
        }
        if count < max_events {
            let stamp =
                path.append_records_checked(std::slice::from_ref(record), initial.as_ref())?;
            return Ok((count + 1, stamp));
        }
    }
    let survivors = max_events.saturating_sub(evict_batch.max(1));
    let hard_limit = EVENT_LOG_MAX_BYTES - incoming_bytes;
    let (mut recent, mut bytes) = recent_records(path, survivors, hard_limit, keep, |_, row| {
        encoded_line_len(row)
    })?;
    let after_read = path.file_stamp()?;
    if !same_optional_stamp(initial.as_ref(), after_read.as_ref()) {
        return Err(io::Error::other("gateway log changed during quota read"));
    }
    if byte_pressure {
        let soft_limit = hard_limit.saturating_sub(EVENT_LOG_RECLAIM_BYTES);
        // 尽量给后续追加留出整批余量，同时保留能与新行共存的最近一条。
        while recent.len() > 1 && bytes > soft_limit {
            let (_, discarded_bytes) = recent.pop_front().expect("超额配额含旧记录");
            bytes -= discarded_bytes;
        }
    }
    path.rewrite_with(|writer| {
        for row in recent.iter().map(|(row, _)| row).chain([record]) {
            serde_json::to_writer(&mut *writer, row).map_err(io::Error::other)?;
            writer.write_all(b"\n")?;
        }
        Ok(())
    })?;
    Ok((recent.len() as u64 + 1, None))
}

/// 只计序列化后的实际字节数，不为可能超限的行分配编码缓冲。
pub(super) fn encoded_line_len(record: &impl Serialize) -> io::Result<usize> {
    struct Size(usize);

    impl Write for Size {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut size = Size(1); // LF
    serde_json::to_writer(&mut size, record).map_err(io::Error::other)?;
    Ok(size.0)
}

#[cfg(test)]
fn file_len(path: &Path) -> io::Result<u64> {
    match open_log_read(path) {
        Ok((_, metadata)) => Ok(metadata.len()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
fn file_and_lines_fit(path: &Path, extra: usize, limit: usize) -> io::Result<bool> {
    file_and_lines_fit_opened(open_log_read(path), extra, limit)
}

fn file_and_lines_fit_opened(
    opened: io::Result<(File, fs::Metadata)>,
    extra: usize,
    limit: usize,
) -> io::Result<bool> {
    let (mut file, metadata) = match opened {
        Ok(handle) => handle,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(extra <= limit),
        Err(error) => return Err(error),
    };
    let current = metadata.len();
    let total = current.saturating_add(extra as u64);
    let limit = limit as u64;
    if total != limit || current == 0 {
        return Ok(total <= limit);
    }
    // 只在恰好满额时额外读尾字节，旧尾行可能还需一个分隔 LF。
    file.seek(SeekFrom::End(-1))?;
    let mut tail = [0];
    file.read_exact(&mut tail)?;
    Ok(tail[0] == b'\n')
}

/// 追加前检查最后一个字节。缺失的分隔符随首条新记录写入，使完整的
/// 旧尾行仍可读，并防止部分写入的旧尾行吞掉下一条完整记录。
#[cfg(any(test, not(unix)))]
pub(super) fn append_records<T: Serialize>(path: &Path, records: &[T]) -> io::Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    append_opened(&mut opts.open(path)?, records).map(|_| ())
}

fn append_opened<T: Serialize>(file: &mut File, records: &[T]) -> io::Result<u64> {
    let metadata = validate_log_file(&file)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o777 != 0o600 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
    }
    let mut line = Vec::new();
    let mut written = 0u64;
    if metadata.len() > 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut tail = [0];
        file.read_exact(&mut tail)?;
        if tail[0] != b'\n' {
            line.push(b'\n');
        }
    }
    for record in records {
        serde_json::to_writer(&mut line, record).map_err(io::Error::other)?;
        line.push(b'\n');
        file.write_all(&line)?;
        written = written.saturating_add(line.len() as u64);
        line.clear();
    }
    Ok(written)
}

#[cfg(test)]
fn rewrite(path: &Path, body: &[u8]) -> io::Result<()> {
    rewrite_with(path, |writer| writer.write_all(body))
}

/// 显式清除时，在 owner 与对应日志写锁保护下先清除旧重写内容。
/// 只接受本日志的固定旧名或本模块生成的 UUID 名称，不跟随链接。
#[cfg(not(unix))]
fn remove_rewrite_temps(path: &Path) -> io::Result<()> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid gateway log path",
        ));
    };
    let prefix = format!("{name}.");
    let mut temps = Vec::new();
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        let filename = entry.file_name();
        let Some(suffix) = filename.to_str().and_then(|n| n.strip_prefix(&prefix)) else {
            continue;
        };
        if suffix != "tmp" && !is_unique_rewrite_temp_suffix(suffix) {
            continue;
        }
        if !entry.file_type()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "gateway log temporary path is not a regular file",
            ));
        }
        temps.push(entry.path());
    }
    for temp in temps {
        fs::remove_file(temp)?;
    }
    Ok(())
}

fn is_unique_rewrite_temp_suffix(suffix: &str) -> bool {
    let Some(value) = suffix.strip_suffix(".tmp") else {
        return false;
    };
    uuid::Uuid::parse_str(value).is_ok_and(|id| {
        id.get_version() == Some(uuid::Version::Random)
            && id.get_variant() == uuid::Variant::RFC4122
            && id.hyphenated().to_string() == value
    })
}

/// 同目录临时文件刷盘后原子替换。仅清理本次独占创建的临时文件；固定
/// 路径已有条目时使用独立后缀，不截断旧版本残留或其他写入者的文件。
#[cfg(not(unix))]
fn rewrite_with(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>,
) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file_name = path.file_name().unwrap_or_default();
    let mut tmp_name = file_name.to_os_string();
    tmp_name.push(".tmp");
    let mut tmp = path.with_file_name(tmp_name);
    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    let file = match opts.open(&tmp) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let mut unique = file_name.to_os_string();
            unique.push(format!(".{}.tmp", uuid::Uuid::new_v4()));
            tmp = path.with_file_name(unique);
            opts.open(&tmp)?
        }
        Err(error) => return Err(error),
    };

    // 先关闭句柄再替换或清理，Windows 同样适用。
    let result = (move || {
        let mut writer = BufWriter::new(file);
        write(&mut writer)?;
        writer.flush()?;
        writer.get_ref().sync_all()
    })()
    .and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

#[cfg(all(unix, test))]
fn rewrite_with(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>,
) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid gateway log path"))?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid gateway log path"))?;
    let dir = open_write_dir(parent)?;
    rewrite_in_dir(&dir, name, write)
}

#[cfg(unix)]
fn rewrite_in_dir(
    dir: &cap_std::fs::Dir,
    name: &std::ffi::OsStr,
    write: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>,
) -> io::Result<()> {
    use cap_std::fs::OpenOptionsExt;
    use std::os::unix::fs::PermissionsExt;
    let mut tmp = name.to_os_string();
    tmp.push(".tmp");
    let mut opts = cap_std::fs::OpenOptions::new();
    opts.create_new(true).write(true).mode(0o600);
    let file = match dir.open_with(&tmp, &opts) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            tmp = name.to_os_string();
            tmp.push(format!(".{}.tmp", uuid::Uuid::new_v4()));
            dir.open_with(&tmp, &opts)?
        }
        Err(error) => return Err(error),
    }
    .into_std();
    let result = (move || {
        if file.metadata()?.permissions().mode() & 0o777 != 0o600 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        let mut writer = BufWriter::new(file);
        write(&mut writer)?;
        writer.flush()?;
        writer.get_ref().sync_all()
    })()
    .and_then(|()| dir.rename(&tmp, dir, name));
    if result.is_err() {
        let _ = dir.remove_file(&tmp);
    }
    result
}

#[cfg(test)]
pub(super) fn test_file_stamp(path: &Path) -> FileStamp {
    let (file, metadata) = open_log_read(path).unwrap();
    FileStamp::from_validated(file, metadata).unwrap()
}

#[cfg(test)]
pub(super) fn assert_stamp_differs_only_by_change_time(before: &FileStamp, after: &FileStamp) {
    assert_eq!(before.id, after.id, "同位改写必须保持同一文件身份");
    assert_eq!(before.len, after.len, "同长度改写必须保持相同字节长度");
    assert_eq!(before.modified, after.modified, "测试前必须恢复原 mtime");
    assert!(
        !before.same_change_time(after),
        "原位改写后状态变更时间必须推进"
    );
    assert!(!before.same_as(after), "变更时间推进后文件版本戳必须失效");
}

#[cfg(test)]
pub(super) fn wait_for_change_time_tick(dir: &Path, target: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let before_meta = fs::metadata(target).unwrap();
        let before = (before_meta.ctime(), before_meta.ctime_nsec());
        let probe = dir.join(".change-time-probe");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            fs::write(&probe, b"tick").unwrap();
            let now_meta = fs::metadata(&probe).unwrap();
            if (now_meta.ctime(), now_meta.ctime_nsec()) != before {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "filesystem ctime clock did not advance within 2s"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let _ = fs::remove_file(&probe);
    }
    #[cfg(windows)]
    {
        let before = windows_change_time(&File::open(target).unwrap()).unwrap();
        let probe = dir.join(".change-time-probe");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            fs::write(&probe, b"tick").unwrap();
            let now = windows_change_time(&File::open(&probe).unwrap()).unwrap();
            if now != before {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "Windows ChangeTime clock did not advance within 2s"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let _ = fs::remove_file(&probe);
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (dir, target);
    }
}

/// 创建指向 `target` 目录的 Windows directory junction（参数顺序与
/// `std::os::windows::fs::symlink_file(target, link)` 一致，不需要管理员或开发者模式）。
#[cfg(all(test, windows))]
pub(super) fn create_junction(target: &Path, link: &Path) {
    let output = std::process::Command::new("cmd.exe")
        .args(["/D", "/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .expect("create test junction");
    assert!(
        output.status.success(),
        "test junction creation failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(all(test, windows))]
pub(super) fn is_reparse_point(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    fs::symlink_metadata(path).unwrap().file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// 尝试创建指向目标文件的 Windows 文件符号链接。无 `SeCreateSymbolicLinkPrivilege`
/// 且未开开发者模式的非提权环境返回 `false`（调用方另有无特权 junction 回归），
/// 其它错误直接 panic，不掩盖异常。
#[cfg(all(test, windows))]
pub(super) fn try_create_file_symlink(target: &Path, link: &Path) -> bool {
    const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;
    match std::os::windows::fs::symlink_file(target, link) {
        Ok(()) => true,
        Err(error) if error.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD) => false,
        Err(error) => panic!("unexpected Windows symlink_file failure: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[cfg(windows)]
    #[test]
    fn cache_identity_distinguishes_windows_log_directories() {
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        let identity = |dir: &Path| {
            BoundLog::open(dir, "events.jsonl", true)
                .unwrap()
                .unwrap()
                .identity()
        };
        let first = identity(left.path());
        assert!(first.same_as(&identity(left.path())));
        assert!(!first.same_as(&identity(right.path())));
    }

    #[cfg(windows)]
    #[test]
    fn windows_change_time_invalidates_file_stamp_after_same_length_overwrite_with_restored_mtime()
    {
        let dir = tempfile::tempdir().unwrap();
        let log = BoundLog::open(dir.path(), "events.jsonl", true)
            .unwrap()
            .unwrap();
        let path = dir.path().join("events.jsonl");
        let mut first = serde_json::to_vec(&serde_json::json!({"id": "old"})).unwrap();
        first.extend(std::iter::repeat_n(b' ', 4096));
        first.push(b'\n');
        fs::write(&path, first).unwrap();

        let (cached_count, cached_stamp) = append_event_record(
            &log,
            &serde_json::json!({"id": "cached"}),
            None,
            3,
            1,
            |_| true,
        )
        .unwrap();
        assert_eq!(cached_count, 2);
        let cached_stamp = cached_stamp.expect("checked append caches Windows FileStamp");
        let metadata = fs::metadata(&path).unwrap();

        wait_for_change_time_tick(dir.path(), &path);
        let mut replacement = Vec::new();
        for id in ["one", "two", "three"] {
            serde_json::to_writer(&mut replacement, &serde_json::json!({"id": id})).unwrap();
            replacement.push(b'\n');
        }
        assert!(replacement.len() < metadata.len() as usize);
        replacement.resize(metadata.len() as usize, b' ');
        fs::write(&path, &replacement).unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(metadata.modified().unwrap()))
            .unwrap();

        let after_stamp = log.file_stamp().unwrap().unwrap();
        assert_stamp_differs_only_by_change_time(&cached_stamp, &after_stamp);
        drop(after_stamp);

        // 传入旧的 (count=2, cached_stamp)：若 ChangeTime 未使缓存失效会直接追加成 4 条；
        // 失效后重新计数为 3，触发淘汰并保留最近 3 条。
        append_event_record(
            &log,
            &serde_json::json!({"id": "four"}),
            Some((cached_count, cached_stamp)),
            3,
            1,
            |_| true,
        )
        .unwrap();

        let ids: Vec<String> = read_event_records::<serde_json::Value>(&log, 10, |_| true)
            .unwrap()
            .into_iter()
            .map(|row| row["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(ids, ["two", "three", "four"]);
    }

    #[cfg(windows)]
    #[test]
    fn windows_reparse_points_reject_final_log_reads_quota_and_append_but_allow_ancestor_junction()
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        };

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();

        // 构造一个不相关普通文件的 FileStamp，用于覆盖 append_records_checked(Some(..)) 路径。
        let unrelated = dir.path().join("unrelated.jsonl");
        fs::write(&unrelated, b"{}\n").unwrap();
        let unrelated_stamp = test_file_stamp(&unrelated);

        let target_dir = dir.path().join("target-dir");
        fs::create_dir(&target_dir).unwrap();
        let sentinel = target_dir.join("sentinel");
        fs::write(&sentinel, b"outside").unwrap();

        let path = real.join("events.jsonl");
        create_junction(&target_dir, &path);
        let log = BoundLog::open(&real, "events.jsonl", true)
            .unwrap()
            .unwrap();

        // 直接验证 validate_log_file 优先命中 FILE_ATTRIBUTE_REPARSE_POINT 分支，
        // 返回 "gateway log is a reparse point" 而非普通目录的 "not a regular file"。
        let raw_reparse = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(&path)
            .unwrap();
        let validate_err = validate_log_file(&raw_reparse).unwrap_err();
        assert_eq!(validate_err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(validate_err.to_string(), "gateway log is a reparse point");
        drop(raw_reparse);

        // 活 junction：读取 / 查询、配额预检、追加路径一律拒绝。
        let read_err = open_log_read(&path).unwrap_err();
        assert_ne!(read_err.kind(), io::ErrorKind::NotFound);
        assert!(scan_lines_bounded(&path, 1024, |_| panic!("followed junction")).is_err());
        assert!(file_len(&path).is_err());
        assert!(file_and_lines_fit(&path, 0, 1024).is_err());
        assert!(log.file_stamp().is_err());
        assert!(log.file_len().is_err());
        assert!(log.file_and_lines_fit(0, 1024).is_err());
        assert!(log
            .scan_lines_bounded(1024, |_| panic!("followed junction"))
            .is_err());
        assert!(read_event_records::<serde_json::Value>(&log, 10, |_| true).is_err());
        assert!(append_records(&path, &[serde_json::json!({"fixture": true})]).is_err());
        assert!(log
            .append_records(&[serde_json::json!({"fixture": true})])
            .is_err());
        assert!(log
            .append_records_checked(&[serde_json::json!({"fixture": true})], None)
            .is_err());
        assert!(log
            .append_records_checked(
                &[serde_json::json!({"fixture": true})],
                Some(&unrelated_stamp),
            )
            .is_err());
        assert!(append_event_record(
            &log,
            &serde_json::json!({"fixture": true}),
            None,
            10,
            1,
            |_| true,
        )
        .is_err());
        assert!(is_reparse_point(&path));
        assert_eq!(fs::read(&sentinel).unwrap(), b"outside");

        // 悬空 junction：若漏掉 FILE_FLAG_OPEN_REPARSE_POINT，Windows 会跟随到缺失目标返回
        // NotFound，导致 file_len / file_stamp / scan_lines_bounded 误当成空日志放行。
        fs::remove_dir_all(&target_dir).unwrap();
        let dangling_read_err = open_log_read(&path).unwrap_err();
        assert_ne!(dangling_read_err.kind(), io::ErrorKind::NotFound);
        assert!(scan_lines_bounded(&path, 1024, |_| panic!("followed dangling junction")).is_err());
        assert!(file_len(&path).is_err());
        assert!(file_and_lines_fit(&path, 0, 1024).is_err());
        assert!(log.file_stamp().is_err());
        assert!(log.file_len().is_err());
        assert!(log.file_and_lines_fit(0, 1024).is_err());
        assert!(read_event_records::<serde_json::Value>(&log, 10, |_| true).is_err());
        let dangling_append_err =
            append_records(&path, &[serde_json::json!({"fixture": true})]).unwrap_err();
        assert_ne!(dangling_append_err.kind(), io::ErrorKind::NotFound);
        let dangling_checked_err = log
            .append_records_checked(
                &[serde_json::json!({"fixture": true})],
                Some(&unrelated_stamp),
            )
            .unwrap_err();
        assert_ne!(dangling_checked_err.kind(), io::ErrorKind::NotFound);
        assert!(append_event_record(
            &log,
            &serde_json::json!({"fixture": true}),
            None,
            10,
            1,
            |_| true,
        )
        .is_err());
        assert!(!target_dir.exists());
        assert!(is_reparse_point(&path));
        fs::remove_dir(&path).unwrap();

        // 若环境允许创建文件符号链接，额外锁定指向普通文件与悬空目标的端到端拒绝语义。
        let target_file = real.join("target");
        fs::write(&target_file, b"{\"fixture\":true}\n").unwrap();
        if try_create_file_symlink(&target_file, &path) {
            let target_stamp = test_file_stamp(&target_file);
            let err = open_log_read(&path).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(err.to_string(), "gateway log is a reparse point");
            assert!(scan_lines_bounded(&path, 1024, |_| panic!("followed symlink")).is_err());
            assert_eq!(
                file_len(&path).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(
                file_and_lines_fit(&path, 0, 1024).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(
                log.file_stamp().unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert!(read_event_records::<serde_json::Value>(&log, 10, |_| true).is_err());
            assert!(append_records(&path, &[serde_json::json!({"new": true})]).is_err());
            assert!(log
                .append_records_checked(&[serde_json::json!({"new": true})], None)
                .is_err());
            // 传入目标文件的真实 FileStamp：若漏掉 FILE_FLAG_OPEN_REPARSE_POINT，
            // 会跟随符号链接命中 target_stamp 并成功向 target_file 追加。
            assert!(log
                .append_records_checked(&[serde_json::json!({"new": true})], Some(&target_stamp))
                .is_err());
            drop(target_stamp);
            assert!(append_event_record(
                &log,
                &serde_json::json!({"new": true}),
                None,
                10,
                1,
                |_| true,
            )
            .is_err());
            assert!(is_reparse_point(&path));
            assert_eq!(fs::read(&target_file).unwrap(), b"{\"fixture\":true}\n");
            fs::remove_file(&path).unwrap();

            let missing = real.join("missing");
            assert!(try_create_file_symlink(&missing, &path));
            let err = open_log_read(&path).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(err.to_string(), "gateway log is a reparse point");
            assert_eq!(
                file_len(&path).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(
                file_and_lines_fit(&path, 0, 1024).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(
                log.file_stamp().unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            let dangling_symlink_append_err =
                append_records(&path, &[serde_json::json!({"new": true})]).unwrap_err();
            assert_ne!(dangling_symlink_append_err.kind(), io::ErrorKind::NotFound);
            let dangling_symlink_checked_err = log
                .append_records_checked(&[serde_json::json!({"new": true})], Some(&unrelated_stamp))
                .unwrap_err();
            assert_ne!(dangling_symlink_checked_err.kind(), io::ErrorKind::NotFound);
            assert!(!missing.exists());
            assert!(is_reparse_point(&path));
            fs::remove_file(&path).unwrap();
        }
        drop(unrelated_stamp);

        // 祖先目录 junction 仍按系统路径规则解析，普通叶日志文件可正常读写与追加。
        fs::write(&path, b"{}\n").unwrap();
        let ancestor = dir.path().join("ancestor");
        create_junction(&real, &ancestor);
        let through_ancestor = ancestor.join("events.jsonl");
        assert_eq!(file_len(&through_ancestor).unwrap(), 3);
        assert!(file_and_lines_fit(&through_ancestor, 64, 1024).unwrap());
        append_records(&through_ancestor, &[serde_json::json!({"fixture": true})]).unwrap();
        let mut lines = Vec::new();
        scan_lines_bounded(&through_ancestor, 1024, |line| lines.push(line.to_owned())).unwrap();
        assert_eq!(lines, ["{}", "{\"fixture\":true}"]);
        let ancestor_log = BoundLog::open(&ancestor, "events.jsonl", true)
            .unwrap()
            .unwrap();
        assert_eq!(
            read_event_records::<serde_json::Value>(&ancestor_log, 10, |_| true)
                .unwrap()
                .len(),
            2
        );
        fs::remove_dir(&ancestor).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn bound_event_operations_keep_the_opened_directory() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("gateway");
        let original = root.path().join("original");
        let log = BoundLog::open(&dir, "events.jsonl", true).unwrap().unwrap();
        append_event_record(&log, &serde_json::json!({"id": 1}), None, 2, 1, |_| true).unwrap();
        fs::rename(&dir, &original).unwrap();
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("events.jsonl"), b"replacement\n").unwrap();
        append_event_record(&log, &serde_json::json!({"id": 2}), None, 2, 1, |_| true).unwrap();
        let records: Vec<serde_json::Value> = read_event_records(&log, 2, |_| true).unwrap();
        assert_eq!(records.len(), 2);
        log.clear().unwrap();
        assert_eq!(fs::read(original.join("events.jsonl")).unwrap(), b"");
        assert_eq!(
            fs::read(dir.join("events.jsonl")).unwrap(),
            b"replacement\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rewrite_stays_in_opened_directory_when_path_is_replaced() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("gateway");
        let original = root.path().join("original");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("events.jsonl");
        fs::write(&path, b"old\n").unwrap();

        rewrite_with(&path, |writer| {
            writer.write_all(b"new\n")?;
            fs::rename(&dir, &original)?;
            fs::create_dir(&dir)?;
            fs::write(dir.join("events.jsonl"), b"other\n")?;
            Ok(())
        })
        .unwrap();

        assert_eq!(fs::read(original.join("events.jsonl")).unwrap(), b"new\n");
        assert_eq!(fs::read(path).unwrap(), b"other\n");
    }

    #[cfg(unix)]
    #[test]
    fn log_read_and_quota_reject_final_symlinks_but_allow_ancestor_links() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        let target = real.join("target");
        fs::write(&target, b"{\"fixture\":true}\n").unwrap();
        let path = real.join("events.jsonl");
        symlink(&target, &path).unwrap();
        assert!(scan_lines_bounded(&path, 1024, |_| panic!("followed link")).is_err());
        assert!(file_len(&path).is_err());
        assert!(file_and_lines_fit(&path, 0, 1024).is_err());
        fs::remove_file(&path).unwrap();
        symlink(real.join("missing"), &path).unwrap();
        assert!(file_len(&path).is_err());
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"{}\n").unwrap();
        let ancestor = dir.path().join("ancestor");
        symlink(&real, &ancestor).unwrap();
        let through_ancestor = ancestor.join("events.jsonl");
        assert_eq!(file_len(&through_ancestor).unwrap(), 3);
        append_records(&through_ancestor, &[serde_json::json!({"fixture": true})]).unwrap();
        let mut lines = Vec::new();
        scan_lines_bounded(&through_ancestor, 1024, |line| lines.push(line.to_owned())).unwrap();
        assert_eq!(lines, ["{}", "{\"fixture\":true}"]);
    }

    #[cfg(unix)]
    #[test]
    fn append_restricts_existing_file_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        fs::write(&path, b"{}\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        append_records(&path, &[serde_json::json!({"fixture": true})]).unwrap();

        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn append_rejects_symlink_without_changing_target() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let path = dir.path().join("events.jsonl");
        fs::write(&target, b"fixture\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        symlink(&target, &path).unwrap();

        assert!(append_records(&path, &[serde_json::json!({"fixture": true})]).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"fixture\n");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }

    #[test]
    fn partial_temp_write_does_not_replace_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        fs::write(&path, b"existing\n").unwrap();

        let error = rewrite_with(&path, |writer| {
            writer.write_all(b"partial")?;
            writer.flush()?;
            Err(io::Error::other("fixture I/O failure"))
        })
        .unwrap_err();

        assert_eq!(error.to_string(), "fixture I/O failure");
        assert_eq!(fs::read(&path).unwrap(), b"existing\n");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        rewrite(&path, b"retry\n").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"retry\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn failed_rewrite_cleans_its_temp_and_allows_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        fs::create_dir(&path).unwrap();
        let sentinel = path.join("sentinel");
        fs::write(&sentinel, b"existing destination").unwrap();

        assert!(rewrite(&path, b"replacement\n").is_err());

        assert_eq!(fs::read(sentinel).unwrap(), b"existing destination");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        fs::remove_dir_all(&path).unwrap();
        rewrite(&path, b"retry\n").unwrap();
        assert_eq!(fs::read(path).unwrap(), b"retry\n");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn rewrite_preserves_a_preexisting_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let peer = dir.path().join("events.jsonl.tmp");
        fs::write(&peer, b"peer temp").unwrap();
        fs::create_dir(&path).unwrap();

        assert!(rewrite(&path, b"replacement\n").is_err());

        assert_eq!(fs::read(&peer).unwrap(), b"peer temp");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        fs::remove_dir(&path).unwrap();
        rewrite(&path, b"retry\n").unwrap();
        assert_eq!(fs::read(path).unwrap(), b"retry\n");
        assert_eq!(fs::read(peer).unwrap(), b"peer temp");
    }
}
