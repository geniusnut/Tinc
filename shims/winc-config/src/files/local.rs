//! 原子写盘所需的本机文件辅助函数（内化自 `winc-backend::local`）。

use std::path::{Path, PathBuf};

/// 把写好的临时文件 `temp` 改名为 `path`，替换原有文件。
///
/// # Errors
///
/// 重命名失败时返回对应的 `std::io::Error`。
pub fn replace_file(temp: &Path, path: &Path) -> std::io::Result<()> {
    std::fs::rename(temp, path)
}

/// 在 `dir` 中创建随机名称的临时文件（`private` 为真时在 Unix 上设为 `0600`）。
///
/// # Errors
///
/// 创建失败或多次重试均重名时返回对应的 `std::io::Error`。
pub fn create_temporary(
    dir: &Path,
    name: &str,
    private: bool,
) -> std::io::Result<(PathBuf, std::fs::File)> {
    use std::hash::{BuildHasher, RandomState};
    use std::io::ErrorKind;

    const NAME_BYTES: usize = 255 - 27;

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;

    let mut end = name.len().min(NAME_BYTES);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    let name = &name[..end];
    let random = RandomState::new();
    let mut last = None;
    for attempt in 0..8u32 {
        let suffix = random.hash_one((std::process::id(), attempt));
        let temp = dir.join(format!(".{name}.tinc-{suffix:016x}.tmp"));
        match options.open(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::from(ErrorKind::AlreadyExists)))
}

/// 尽量恢复原文件权限；文件系统不支持时忽略。
///
/// # Errors
///
/// 设置权限因其他原因失败时返回对应的 `std::io::Error`。
pub fn restore_permissions(
    file: &std::fs::File,
    permissions: std::fs::Permissions,
) -> std::io::Result<()> {
    match file.set_permissions(permissions) {
        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => Ok(()),
        result => result,
    }
}

/// 将文件内容同步到磁盘（macOS 优先使用 `F_BARRIERFSYNC`，不支持时回退 `fsync`）。
///
/// # Errors
///
/// 底层同步调用失败时返回对应的 `std::io::Error`。
#[cfg(target_vendor = "apple")]
#[allow(unsafe_code)]
pub fn sync_file(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = file.as_raw_fd();
    // SAFETY: `fd` 来自存活借用的 `file`，命令码为整数常量，无指针参数。
    if unsafe { libc::fcntl(fd, libc::F_BARRIERFSYNC) } == 0 {
        return Ok(());
    }
    match file.sync_all() {
        Err(e)
            if matches!(
                e.raw_os_error(),
                Some(libc::ENOTSUP | libc::ENOTTY | libc::EINVAL)
            ) =>
        {
            // SAFETY: 同上，`fsync` 仅接收有效文件描述符。
            match unsafe { libc::fsync(fd) } {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            }
        }
        other => other,
    }
}

/// 将文件内容同步到磁盘。
///
/// # Errors
///
/// `sync_all` 失败时返回对应的 `std::io::Error`。
#[cfg(not(target_vendor = "apple"))]
pub fn sync_file(file: &std::fs::File) -> std::io::Result<()> {
    file.sync_all()
}

/// 尽力同步目录项（macOS 已由 `sync_file` 保障写入顺序）。
pub fn sync_dir(dir: &Path) {
    #[cfg(all(unix, not(target_vendor = "apple")))]
    if let Ok(dir) = std::fs::File::open(dir) {
        let _ = dir.sync_all();
    }
    #[cfg(any(not(unix), target_vendor = "apple"))]
    let _ = dir;
}
