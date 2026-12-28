//! Unix PTY 子进程派生、Shell 集成脚本注入与进程名/路径解析工具。

#![allow(unsafe_code)]

use std::collections::BTreeMap;
use std::ffi::CString;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use winc_pty::protocol::Size;

use std::sync::OnceLock;

/// 缓存当前 `tinc-pty` 进程有效 UID（用于仅在非 root 用户提权到 `uid == 0` 时标记 `Root`）。
fn self_uid() -> u32 {
    static UID: OnceLock<u32> = OnceLock::new();
    // SAFETY: `geteuid` 无参数、线程安全且无失败路径。
    *UID.get_or_init(|| unsafe { libc::geteuid() })
}

#[cfg(target_os = "macos")]
fn process_short_name(pid: libc::pid_t) -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` 为有效栈上缓冲区，长度通过 `buf.len()` 如实传入。
    let n = unsafe { libc::proc_name(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    (n > 0).then(|| String::from_utf8_lossy(&buf[..n as usize]).into_owned())
}

#[cfg(target_os = "macos")]
const MAX_P_COMM_LEN: usize = 16;

/// 判定 macOS `kinfo_proc.p_comm` 是否需要再补调 `proc_name` 获取完整进程名：
/// 仅在 `p_comm` 为空，或满 16 字节可能被截断且非提权 root 进程时补调（root 进程调 `proc_name` 必返回 `EPERM`）。
#[cfg(target_os = "macos")]
fn needs_full_proc_name(comm_len: usize, elevated_root: bool) -> bool {
    comm_len == 0 || (comm_len >= MAX_P_COMM_LEN && !elevated_root)
}

#[cfg(target_os = "macos")]
pub(super) fn process_info(pid: libc::pid_t) -> Option<(String, bool)> {
    // 64-bit Darwin `struct kinfo_proc` 稳定 ABI 偏移（已对 macOS SDK `<sys/sysctl.h>` 实测校验）。
    // 使用 `sysctl(KERN_PROC_PID)` 而非 `proc_pidinfo`，因为非 root 进程读取 `uid == 0` 进程时
    // `proc_pidinfo`/`proc_name` 会返回 `EPERM`，而 `sysctl` 仍可正常读取。
    const KINFO_PROC_SIZE: usize = 648;
    const OFF_P_COMM: usize = 243;
    const LEN_P_COMM: usize = MAX_P_COMM_LEN + 1;
    const OFF_CR_UID: usize = 420;

    let mut buf = [0u8; KINFO_PROC_SIZE];
    let mut mib = [
        libc::CTL_KERN,
        libc::KERN_PROC,
        libc::KERN_PROC_PID,
        pid as libc::c_int,
    ];
    let mut len = buf.len();
    // SAFETY: `buf` 为栈上 648 字节有效缓冲区，`mib` 指向 4 个有效 `c_int` 元素。
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buf.as_mut_ptr().cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len < OFF_CR_UID + 4 {
        return None;
    }
    let uid = u32::from_ne_bytes([
        buf[OFF_CR_UID],
        buf[OFF_CR_UID + 1],
        buf[OFF_CR_UID + 2],
        buf[OFF_CR_UID + 3],
    ]);
    let elevated_root = self_uid() != 0 && uid == 0;
    let comm = &buf[OFF_P_COMM..OFF_P_COMM + LEN_P_COMM];
    let end = comm.iter().position(|&b| b == 0).unwrap_or(comm.len());
    let comm_name = || (end > 0).then(|| String::from_utf8_lossy(&comm[..end]).into_owned());
    let name = if needs_full_proc_name(end, elevated_root) {
        process_short_name(pid).or_else(comm_name)
    } else {
        comm_name()
    }?;
    Some((name, elevated_root))
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::{needs_full_proc_name, process_info, self_uid};

    #[test]
    fn macos_process_info_reads_root_launchd_and_self() {
        let (self_name, self_elevated) = process_info(std::process::id() as libc::pid_t).unwrap();
        assert!(!self_name.is_empty());
        assert!(!self_elevated || self_uid() == 0);

        if self_uid() != 0 {
            let (init_name, init_elevated) = process_info(1).expect("sysctl must read pid 1");
            assert_eq!(init_name, "launchd");
            assert!(init_elevated);
        }
    }

    #[test]
    fn macos_needs_full_proc_name_skips_short_and_root_names() {
        assert!(needs_full_proc_name(0, false));
        assert!(needs_full_proc_name(0, true));
        assert!(!needs_full_proc_name(1, false));
        assert!(!needs_full_proc_name(15, false));
        assert!(!needs_full_proc_name(15, true));
        assert!(needs_full_proc_name(16, false));
        assert!(!needs_full_proc_name(16, true));
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn process_short_name(pid: libc::pid_t) -> Option<String> {
    let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let trimmed = name.trim_end();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn process_info(pid: libc::pid_t) -> Option<(String, bool)> {
    use std::os::unix::fs::MetadataExt;
    let name = process_short_name(pid)?;
    let elevated_root = self_uid() != 0
        && std::fs::metadata(format!("/proc/{pid}"))
            .ok()
            .is_some_and(|m| m.uid() == 0);
    Some((name, elevated_root))
}

/// 复用 `winc_pty::scripts` 为 zsh/bash/fish 注入 Shell 集成（OSC 133 命令块、OSC 7 CWD 与 `WINC_NONCE`）。
pub(super) fn inject_shell_integration(
    dir: &[u8],
    program: &[u8],
    args: &mut Vec<Vec<u8>>,
    login: &mut bool,
    env: &mut Vec<(Vec<u8>, Vec<u8>)>,
) -> Option<String> {
    if !args.is_empty() || dir.is_empty() {
        return None;
    }
    let dir_path = Path::new(std::ffi::OsStr::from_bytes(dir));
    let name = program.rsplit(|&b| b == b'/').next().unwrap_or(program);
    let scripts = match name {
        b"zsh" => winc_pty::scripts::ZSH,
        b"bash" => winc_pty::scripts::BASH,
        b"fish" => winc_pty::scripts::FISH,
        _ => return None,
    };
    write_integration_scripts(dir_path, scripts).ok()?;
    write_integration_scripts(dir_path, winc_pty::scripts::PYTHON).ok()?;

    let mut raw = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut raw))
        .ok()?;
    let mut nonce = String::with_capacity(32);
    for b in raw {
        use std::fmt::Write as _;
        let _ = write!(nonce, "{b:02x}");
    }

    set_env_var(env, b"WINC_NONCE", nonce.as_bytes().to_vec());
    let join_bytes = |rel: &str| dir_path.join(rel).as_os_str().as_bytes().to_vec();
    match name {
        b"zsh" => {
            if let Some(old) = take_env_var(env, b"ZDOTDIR") {
                set_env_var(env, b"WINC_ZDOTDIR", old);
            }
            set_env_var(env, b"ZDOTDIR", join_bytes("zsh"));
        }
        b"bash" => {
            if *login {
                *login = false;
                set_env_var(env, b"WINC_BASH_LOGIN", b"1".to_vec());
            }
            args.extend([b"--rcfile".to_vec(), join_bytes("bash/winc.bash")]);
        }
        _ => {
            let mut dirs = join_bytes("fish");
            dirs.push(b':');
            match take_env_var(env, b"XDG_DATA_DIRS") {
                Some(old) => {
                    dirs.extend_from_slice(&old);
                    set_env_var(env, b"WINC_XDG_DATA_DIRS", old);
                }
                None => dirs.extend_from_slice(b"/usr/local/share:/usr/share"),
            }
            set_env_var(env, b"XDG_DATA_DIRS", dirs);
        }
    }
    Some(nonce)
}

fn write_integration_scripts(dir: &Path, scripts: &[(&str, &str)]) -> io::Result<()> {
    for &(rel, body) in scripts {
        let target = dir.join(rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if std::fs::read(&target).ok().as_deref() != Some(body.as_bytes()) {
            std::fs::write(&target, body.as_bytes())?;
        }
    }
    Ok(())
}

fn set_env_var(env: &mut Vec<(Vec<u8>, Vec<u8>)>, key: &[u8], val: Vec<u8>) {
    if let Some((_, existing)) = env.iter_mut().find(|(k, _)| k.as_slice() == key) {
        *existing = val;
    } else {
        env.push((key.to_vec(), val));
    }
}

fn take_env_var(env: &mut Vec<(Vec<u8>, Vec<u8>)>, key: &[u8]) -> Option<Vec<u8>> {
    let idx = env.iter().position(|(k, _)| k.as_slice() == key)?;
    Some(env.remove(idx).1)
}

pub(super) fn resolve_executable(program: &[u8], extra_env: &[(Vec<u8>, Vec<u8>)]) -> Option<PathBuf> {
    let prog_str = std::str::from_utf8(program).ok()?;
    let path = Path::new(prog_str);
    if prog_str.contains('/') {
        return path.is_file().then(|| path.to_path_buf());
    }
    let path_val = extra_env
        .iter()
        .find(|(k, _)| k.as_slice() == b"PATH")
        .and_then(|(_, v)| std::str::from_utf8(v).ok().map(str::to_owned))
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".to_owned());
    for dir in std::env::split_paths(&path_val) {
        let cand = dir.join(prog_str);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn current_user_passwd_bytes(field: fn(&libc::passwd) -> *const libc::c_char) -> Option<Vec<u8>> {
    // SAFETY: `getpwuid` 在单线程辅助进程中调用，判空后立即复制字节。
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if pw.is_null() {
            return None;
        }
        let ptr = field(&*pw);
        if ptr.is_null() {
            return None;
        }
        let bytes = std::ffi::CStr::from_ptr(ptr).to_bytes();
        (!bytes.is_empty()).then(|| bytes.to_vec())
    }
}

fn valid_dir_cstring(bytes: &[u8]) -> Option<CString> {
    if bytes.is_empty() || !Path::new(std::ffi::OsStr::from_bytes(bytes)).is_dir() {
        return None;
    }
    CString::new(bytes).ok()
}

pub(super) fn user_login_shell() -> Option<Vec<u8>> {
    current_user_passwd_bytes(|pw| pw.pw_shell)
}

pub(super) fn resolve_spawn_cwd(cwd: &[u8], env_map: &BTreeMap<Vec<u8>, Vec<u8>>) -> Option<CString> {
    valid_dir_cstring(cwd)
        .or_else(|| {
            env_map
                .get(b"HOME".as_slice())
                .and_then(|home| valid_dir_cstring(home))
        })
        .or_else(|| current_user_passwd_bytes(|pw| pw.pw_dir).and_then(|d| valid_dir_cstring(&d)))
}

pub(super) fn spawn_unix_pty(
    resolved_program: &Path,
    raw_program: &[u8],
    args: &[Vec<u8>],
    login: bool,
    cwd: &[u8],
    extra_env: &[(Vec<u8>, Vec<u8>)],
    size: Size,
) -> Result<(OwnedFd, libc::pid_t, String), String> {
    let mut master_fd: RawFd = -1;
    let mut slave_fd: RawFd = -1;
    #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
    let mut ws = libc::winsize {
        ws_row: size.rows.max(1),
        ws_col: size.cols.max(1),
        ws_xpixel: size.width,
        ws_ypixel: size.height,
    };
    #[cfg(target_os = "macos")]
    let ws_ptr = &mut ws;
    #[cfg(not(target_os = "macos"))]
    let ws_ptr = &ws;
    // SAFETY: `openpty` 写入有效栈变量 `master_fd`/`slave_fd`，`ws` 为有效 `winsize`。
    if unsafe {
        libc::openpty(
            &mut master_fd,
            &mut slave_fd,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            ws_ptr,
        )
    } != 0
    {
        return Err(format!("openpty failed: {}", io::Error::last_os_error()));
    }
    // SAFETY: `openpty` 返回的两个 fd 归本函数独占。
    let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
    // SAFETY: 同上，包装 `slave_fd` 保证错误路径不泄漏。
    let slave = unsafe { OwnedFd::from_raw_fd(slave_fd) };

    // SAFETY: 为 `master` 设置 `O_NONBLOCK` 和 `FD_CLOEXEC`。
    unsafe {
        let flags = libc::fcntl(master.as_raw_fd(), libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
    }

    // 在 fork 之前构建所有 CString，避免子进程内堆分配。
    let prog_c = CString::new(resolved_program.as_os_str().as_bytes())
        .map_err(|_| "program path contains interior NUL".to_owned())?;
    let base_name = raw_program
        .rsplit(|&b| b == b'/')
        .next()
        .unwrap_or(raw_program);
    let argv0_bytes = if login {
        [b"-".as_slice(), base_name].concat()
    } else {
        raw_program.to_vec()
    };
    let mut argv_c: Vec<CString> = Vec::with_capacity(args.len() + 1);
    argv_c.push(
        CString::new(argv0_bytes).map_err(|_| "argv0 contains interior NUL".to_owned())?,
    );
    for a in args {
        argv_c.push(CString::new(a.as_slice()).map_err(|_| "arg contains interior NUL".to_owned())?);
    }
    let mut argv_ptrs: Vec<*const libc::c_char> = argv_c.iter().map(|s| s.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());

    let mut env_map: BTreeMap<Vec<u8>, Vec<u8>> = std::env::vars_os()
        .map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec()))
        .collect();
    env_map
        .entry(b"TERM".to_vec())
        .or_insert_with(|| b"xterm-256color".to_vec());
    env_map
        .entry(b"COLORTERM".to_vec())
        .or_insert_with(|| b"truecolor".to_vec());
    for (k, v) in extra_env {
        env_map.insert(k.clone(), v.clone());
    }
    let cwd_c = resolve_spawn_cwd(cwd, &env_map);
    let mut env_c: Vec<CString> = Vec::with_capacity(env_map.len());
    for (k, v) in env_map {
        let mut kv = Vec::with_capacity(k.len() + 1 + v.len());
        kv.extend_from_slice(&k);
        kv.push(b'=');
        kv.extend_from_slice(&v);
        if let Ok(cs) = CString::new(kv) {
            env_c.push(cs);
        }
    }
    let mut env_ptrs: Vec<*const libc::c_char> = env_c.iter().map(|s| s.as_ptr()).collect();
    env_ptrs.push(std::ptr::null());

    // SAFETY: 所有指针已在 fork 前分配完备；子进程仅执行 async-signal-safe 系统调用并立即 `execve` 或 `_exit`。
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(format!("fork failed: {}", io::Error::last_os_error()));
    }
    if pid == 0 {
        // SAFETY: 子进程内建立新会话并绑定控制终端、重定向 stdio、关闭多余 fd 后 `execve`。
        unsafe {
            let sfd = slave.as_raw_fd();
            libc::close(master.as_raw_fd());
            libc::setsid();
            #[allow(clippy::useless_conversion)]
            let _ = libc::ioctl(sfd, libc::TIOCSCTTY.into(), 0);
            libc::dup2(sfd, libc::STDIN_FILENO);
            libc::dup2(sfd, libc::STDOUT_FILENO);
            libc::dup2(sfd, libc::STDERR_FILENO);
            if sfd > libc::STDERR_FILENO {
                libc::close(sfd);
            }
            for fd in 3..256 {
                libc::close(fd);
            }
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            libc::signal(libc::SIGTERM, libc::SIG_DFL);
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            if let Some(dir) = &cwd_c {
                let _ = libc::chdir(dir.as_ptr());
            }
            libc::execve(prog_c.as_ptr(), argv_ptrs.as_ptr(), env_ptrs.as_ptr());
            libc::_exit(127);
        }
    }
    drop(slave);
    let effective_cwd = cwd_c
        .as_ref()
        .map(|cs| String::from_utf8_lossy(cs.as_bytes()).into_owned())
        .unwrap_or_else(|| String::from_utf8_lossy(cwd).into_owned());
    Ok((master, pid, effective_cwd))
}
