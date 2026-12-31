use kaya_pty_protocol::{PaneId, ScrollbackOffset, ScrollbackRangeChunk};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const DEFAULT_SCROLLBACK_CAP_BYTES: u64 = 10 * 1024 * 1024;
const MIN_ROTATION_CAP_BYTES: u64 = 64;

pub struct ScrollbackFile {
    path: PathBuf,
    cap_bytes: u64,
    keep_bytes: u64,
    file: Option<File>,
    written: u64,
    file_start_offset: u64,
    monotonic_written: u64,
}

fn ensure_secure_parent(parent: &Path) -> io::Result<()> {
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    match std::fs::symlink_metadata(parent) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "scrollback parent must be a real directory",
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o777 != 0o700 {
                    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
                }
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)?;
            }
            #[cfg(not(unix))]
            std::fs::create_dir_all(parent)?;
            let meta = std::fs::symlink_metadata(parent)?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "scrollback parent is not a real directory",
                ));
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn open_secure_log_raw(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        ensure_secure_parent(parent)?;
    }
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "scrollback path must be a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o777 != 0o600 {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(file)
}

#[cfg(unix)]
fn unlock_fd(f: &File) {
    unsafe {
        libc::flock(std::os::fd::AsRawFd::as_raw_fd(f), libc::LOCK_UN);
    }
}
#[cfg(unix)]
fn same_inode(path: &Path, f: &File) -> io::Result<Option<bool>> {
    use std::os::unix::fs::MetadataExt;
    let m = f.metadata()?;
    match std::fs::symlink_metadata(path) {
        Ok(c) => Ok(Some(
            !c.file_type().is_symlink() && c.dev() == m.dev() && c.ino() == m.ino(),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}
#[cfg(unix)]
fn unlink_if_same_inode(path: &Path, f: &File) -> io::Result<()> {
    match same_inode(path, f) {
        Ok(Some(true)) => match std::fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
        Ok(None) => Ok(()),
        Ok(Some(false)) => Err(io::Error::new(io::ErrorKind::WouldBlock, "replaced")),
        Err(e) => Err(e),
    }
}
#[cfg(unix)]
pub(crate) fn delete_idle_scrollback_file(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut o = OpenOptions::new();
    o.read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    let f = match o.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !f.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not regular"));
    }
    let fd = std::os::fd::AsRawFd::as_raw_fd(&f);
    if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let res = unlink_if_same_inode(path, &f);
    unlock_fd(&f);
    res
}
pub(crate) fn open_secure_log_with_hook(
    path: &Path,
    mut hook: Option<&dyn Fn()>,
) -> io::Result<File> {
    for _ in 0..8 {
        let file = open_secure_log_raw(path)?;
        if let Some(f) = hook.take() {
            f();
        }
        #[cfg(unix)]
        {
            let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
            if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return Err(io::Error::last_os_error());
            }
            if same_inode(path, &file).unwrap_or(None) != Some(true) {
                unlock_fd(&file);
                continue;
            }
        }
        return Ok(file);
    }
    Err(io::Error::new(io::ErrorKind::WouldBlock, "replaced"))
}
fn open_secure_log(path: &Path) -> io::Result<File> {
    open_secure_log_with_hook(path, None)
}

impl ScrollbackFile {
    pub fn open_for_pane(terminal_dir: &Path, pane_id: &PaneId) -> io::Result<Self> {
        Self::open_with_cap(
            terminal_dir.join(format!("{}.log", pane_id.as_str())),
            DEFAULT_SCROLLBACK_CAP_BYTES,
        )
    }

    pub fn open_with_cap(path: PathBuf, cap_bytes: u64) -> io::Result<Self> {
        let cap = cap_bytes.max(MIN_ROTATION_CAP_BYTES);
        let keep = (((cap as u128) * 3) / 4).max(1) as u64;
        let mut file = open_secure_log(&path)?;
        let len = file.metadata()?.len();
        let (written, file_start_offset) = if len > cap {
            file.seek(SeekFrom::Start(len - keep))?;
            let mut tail = vec![0u8; keep as usize];
            file.read_exact(&mut tail)?;
            file.seek(SeekFrom::Start(0))?;
            file.write_all(&tail)?;
            file.set_len(keep)?;
            (keep, len - keep)
        } else {
            (len, 0)
        };
        Ok(Self {
            path,
            cap_bytes: cap,
            keep_bytes: keep,
            file: Some(file),
            written,
            file_start_offset,
            monotonic_written: len,
        })
    }

    pub fn offset(&self) -> ScrollbackOffset {
        ScrollbackOffset {
            monotonic_written: self.monotonic_written,
            file_start_offset: self.file_start_offset,
        }
    }

    pub fn append(&mut self, bytes: &[u8], enabled: bool) -> io::Result<ScrollbackOffset> {
        if !enabled || bytes.is_empty() {
            return Ok(self.offset());
        }
        if self.file.is_none() {
            let f = open_secure_log(&self.path)?;
            f.set_len(0)?;
            self.file = Some(f);
            self.written = 0;
        }
        let f = self.file.as_mut().expect("opened");
        let add = bytes.len() as u64;
        let disk_len = f.metadata()?.len().min(self.written);
        if disk_len.saturating_add(add) <= self.cap_bytes {
            f.seek(SeekFrom::Start(disk_len))?;
            f.write_all(bytes)?;
            self.written = disk_len + add;
            self.monotonic_written += add;
        } else {
            let mut retained = Vec::with_capacity(self.keep_bytes as usize);
            if add >= self.keep_bytes {
                retained.extend_from_slice(&bytes[(add - self.keep_bytes) as usize..]);
            } else {
                let need_old = (self.keep_bytes - add).min(disk_len);
                f.seek(SeekFrom::Start(disk_len - need_old))?;
                let mut old_buf = vec![0u8; need_old as usize];
                f.read_exact(&mut old_buf)?;
                retained.extend_from_slice(&old_buf);
                retained.extend_from_slice(bytes);
            }
            f.seek(SeekFrom::Start(0))?;
            f.write_all(&retained)?;
            f.set_len(retained.len() as u64)?;
            self.monotonic_written += add;
            self.written = retained.len() as u64;
            self.file_start_offset = self.monotonic_written.saturating_sub(self.written);
        }
        Ok(self.offset())
    }

    pub fn read_range(
        &mut self,
        baseline_monotonic: u64,
        max_bytes: usize,
    ) -> io::Result<ScrollbackRangeChunk> {
        let offset = self.offset();
        if baseline_monotonic >= self.monotonic_written {
            return Ok(ScrollbackRangeChunk {
                data: Vec::new(),
                offset,
                truncated_before_baseline: false,
            });
        }
        if self.written == 0 || max_bytes == 0 || self.file.is_none() {
            return Ok(ScrollbackRangeChunk {
                data: Vec::new(),
                offset,
                truncated_before_baseline: true,
            });
        }
        let f = self.file.as_mut().expect("checked");
        let truncated_before = baseline_monotonic < self.file_start_offset;
        let in_file_start = baseline_monotonic.saturating_sub(self.file_start_offset);
        let available = self.written.saturating_sub(in_file_start);
        if available == 0 {
            return Ok(ScrollbackRangeChunk {
                data: Vec::new(),
                offset,
                truncated_before_baseline: truncated_before,
            });
        }
        let cap = max_bytes as u64;
        let (read_from, read_len, truncated) = if available > cap {
            (self.written - cap, cap as usize, true)
        } else {
            (in_file_start, available as usize, truncated_before)
        };
        f.seek(SeekFrom::Start(read_from))?;
        let mut data = vec![0u8; read_len];
        f.read_exact(&mut data)?;
        Ok(ScrollbackRangeChunk {
            data,
            offset,
            truncated_before_baseline: truncated,
        })
    }

    pub fn release_file(&mut self) {
        if let Some(f) = self.file.take() {
            #[cfg(unix)]
            unlock_fd(&f);
        }
    }

    pub fn delete(&mut self) -> io::Result<()> {
        let Some(f) = self.file.as_ref() else {
            return Ok(());
        };
        #[cfg(unix)]
        unlink_if_same_inode(&self.path, f)?;
        #[cfg(not(unix))]
        {
            let _ = f;
            match std::fs::remove_file(&self.path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        self.release_file();
        self.written = 0;
        self.file_start_offset = self.monotonic_written;
        Ok(())
    }
}

impl Drop for ScrollbackFile {
    fn drop(&mut self) {
        self.release_file();
    }
}
