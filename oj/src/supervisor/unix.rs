//! Unix 监督者进程原语：FD 继承卫生、独立进程组与父死子随。

use std::io;
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Stdio;

use serde_json::Value;

use super::ipc::{SupToWorker, write_frame};
use crate::args::ServeArgs;

pub fn set_cloexec(fd: RawFd, on: bool) -> io::Result<()> {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags == -1 {
            return Err(io::Error::last_os_error());
        }
        let next = if on {
            flags | libc::FD_CLOEXEC
        } else {
            flags & !libc::FD_CLOEXEC
        };
        if libc::fcntl(fd, libc::F_SETFD, next) == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub fn init_subreaper() {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
    }
}

/// 在独立进程组 spawn 一个 worker：仅清除监听 FD 与该 worker 控制 FD 的 `CLOEXEC`，
/// 其余继承 FD（含 `--daemon` 就绪写端）保持 `CLOEXEC`，`setpgid(0,0)` 隔离进程组。
pub fn spawn_worker(
    args: &ServeArgs,
    listen_fd: RawFd,
    ctrl_fd: RawFd,
) -> io::Result<tokio::process::Child> {
    let exe = std::env::current_exe()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("serve");
    if let Some(c) = &args.config {
        cmd.arg("-c").arg(c);
    }
    if let Some(d) = &args.config_dir {
        cmd.arg("--config-dir").arg(d);
    }
    if let Some(b) = &args.base {
        cmd.arg("-b").arg(b);
    }
    if let Some(d) = &args.api_path {
        cmd.arg("--api-path").arg(d);
    }
    if let Some(m) = &args.module_root {
        cmd.arg("--module-root").arg(m);
    }
    for app in &args.app_path {
        cmd.arg("--app-path").arg(app);
    }
    if let Some(c) = &args.cert_path {
        cmd.arg("--cert-path").arg(c);
    }
    if let Some(k) = &args.key_path {
        cmd.arg("--key-path").arg(k);
    }
    if args.console_log {
        cmd.arg("--console-log");
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .env("OJ_SUPERVISOR_FD", ctrl_fd.to_string());
    unsafe {
        cmd.pre_exec(move || {
            // pre_exec 内只做 async-signal-safe 调用：禁分配、禁日志、禁 env 修改。
            if libc::fcntl(listen_fd, libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::fcntl(ctrl_fd, libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::setpgid(0, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    tokio::process::Command::from(cmd).spawn()
}

/// worker 启动接管控制 FD：立即重设 `FD_CLOEXEC`，并在 Linux 设置 `PDEATHSIG` 后复查父进程。
pub fn adopt_control_fd(fd: RawFd) -> io::Result<std::os::unix::net::UnixStream> {
    set_cloexec(fd, true)?;
    let stream = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) };
    stream.set_nonblocking(true)?;
    #[cfg(target_os = "linux")]
    unsafe {
        let ppid = libc::getppid();
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);
        if libc::getppid() != ppid || ppid <= 1 {
            libc::_exit(0);
        }
    }
    Ok(stream)
}

/// 接管继承监听 FD：重设 `FD_CLOEXEC` + 非阻塞，供 Tokio 注册。
pub fn adopt_listen_fd(fd: RawFd) -> io::Result<tokio::net::TcpListener> {
    set_cloexec(fd, true)?;
    let std_l = unsafe { std::net::TcpListener::from_raw_fd(fd) };
    std_l.set_nonblocking(true)?;
    tokio::net::TcpListener::from_std(std_l)
}

/// 仅强杀该 worker 的进程组（`setpgid(0,0)` 保证负 PID 只命中该 worker 及其子进程）。
pub fn kill_group(pid: u32) {
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

pub fn to_std_stream(s: std::os::unix::net::UnixStream) -> io::Result<tokio::net::UnixStream> {
    s.set_nonblocking(true)?;
    tokio::net::UnixStream::from_std(s)
}

/// 发送初始化帧（携带监听 FD 号与生效文档）。
pub async fn send_init(
    w: &mut tokio::net::UnixStream,
    listen_fd: RawFd,
    worker_index: usize,
    generation: u64,
    dsn_mode: bool,
    config_dir: &std::path::Path,
    top: &Value,
) -> io::Result<()> {
    write_frame(
        w,
        &SupToWorker::Init {
            listen_fd,
            worker_index,
            generation,
            dsn_mode,
            config_dir: config_dir.display().to_string(),
            top: top.clone(),
        },
    )
    .await
}
