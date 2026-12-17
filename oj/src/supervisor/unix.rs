//! Unix 监督者进程原语：FD 继承卫生、独立进程组与父死子随。

use std::io;
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Stdio;

use serde_json::Value;

use super::ipc::{ControlIo, SupToWorker};
use super::{SpawnedTransport, SupToWorker as InitFrame};
use crate::args::ServeArgs;

pub fn spawn_transport(
    args: &ServeArgs,
    listener: &tokio::net::TcpListener,
) -> io::Result<SpawnedTransport> {
    let mut pair = [0i32; 2];
    if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, pair.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let (parent_fd, child_fd) = (pair[0], pair[1]);
    for fd in pair {
        set_cloexec(fd, true)?;
    }
    let child = spawn_worker(args, std::os::fd::AsRawFd::as_raw_fd(listener), child_fd)?;
    unsafe { libc::close(child_fd) };
    let pid = child.id().expect("spawned child pid");
    let std_stream = unsafe { std::os::unix::net::UnixStream::from_raw_fd(parent_fd) };
    let stream = to_std_stream(std_stream)?;
    Ok(SpawnedTransport {
        child,
        pid,
        ctrl: Some(Box::new(stream)),
        listen_fd: std::os::fd::AsRawFd::as_raw_fd(listener),
    })
}

#[allow(clippy::too_many_arguments)]
pub fn make_init(
    listener: &tokio::net::TcpListener,
    worker_index: usize,
    generation: u64,
    dsn_mode: bool,
    config_dir: &std::path::Path,
    top: &Value,
    _transport: &SpawnedTransport,
    #[cfg(unix)] _job: &(),
) -> io::Result<InitFrame> {
    Ok(InitFrame::Init {
        listen_fd: std::os::fd::AsRawFd::as_raw_fd(listener),
        worker_index,
        generation,
        dsn_mode,
        config_dir: config_dir.display().to_string(),
        top: top.clone(),
    })
}

pub fn is_worker_env() -> bool {
    std::env::var_os("OJ_SUPERVISOR_FD").is_some()
}

pub fn adopt_control() -> io::Result<Box<dyn ControlIo>> {
    let raw_fd: i32 = std::env::var("OJ_SUPERVISOR_FD")
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "missing OJ_SUPERVISOR_FD"))?
        .parse()
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("bad OJ_SUPERVISOR_FD: {e}"),
            )
        })?;
    let std_ctrl = adopt_control_fd(raw_fd)?;
    Ok(Box::new(to_std_stream(std_ctrl)?))
}

pub fn adopt_listener(init: &SupToWorker) -> io::Result<tokio::net::TcpListener> {
    let SupToWorker::Init { listen_fd, .. } = init else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected init frame",
        ));
    };
    adopt_listen_fd(*listen_fd)
}

pub fn kill_pid(pid: u32) {
    kill_group(pid);
}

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

/// worker 子进程命令（unix）：复用 [`daemon_reexec_cmd`](crate::serve_cmd::daemon_reexec_cmd)
/// 的双闸门解析（非空 `OJ_BUNDLED_LD` 且 `current_exe()` 为 ld-linux 映像）：打包形态下
/// 进程映像是随包 ld-linux，直接 `Command::new(current_exe())` + serve 参数 →
/// `ld-linux serve -c …` 把子命令当共享对象，glibc 发行版 `oj serve` 起不来。非打包形态
/// 或外部残留 `OJ_BUNDLED_LD`（普通二进制映像）直通 `current_exe()`。
pub fn worker_reexec_cmd(args: &ServeArgs) -> io::Result<std::process::Command> {
    let mut cmd =
        crate::serve_cmd::daemon_reexec_cmd().map_err(|e| io::Error::other(e.to_string()))?;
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
    Ok(cmd)
}

/// 在独立进程组 spawn 一个 worker：仅清除监听 FD 与该 worker 控制 FD 的 `CLOEXEC`，
/// 其余继承 FD（含 `--daemon` 就绪写端）保持 `CLOEXEC`，`setpgid(0,0)` 隔离进程组。
pub fn spawn_worker(
    args: &ServeArgs,
    listen_fd: RawFd,
    ctrl_fd: RawFd,
) -> io::Result<tokio::process::Child> {
    let mut cmd = worker_reexec_cmd(args)?;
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
