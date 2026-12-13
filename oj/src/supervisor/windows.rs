//! Windows 监督者进程原语：GUID 单次命名管道、WSADuplicateSocketW 监听传递与 Job Object 回收。

use std::ffi::c_void;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::io::{AsRawSocket, FromRawSocket, RawSocket};
use std::path::Path;
use std::ptr::{null, null_mut};

use serde_json::Value;
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, LocalFree};
use windows_sys::Win32::Networking::WinSock::{
    FROM_PROTOCOL_INFO, INVALID_SOCKET, SOCKET, WSA_FLAG_NO_HANDLE_INHERIT, WSADATA,
    WSADuplicateSocketW, WSAGetLastError, WSAPROTOCOL_INFOW, WSASocketW, WSAStartup,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
};
use windows_sys::Win32::System::Com::CoCreateGuid;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Pipes::{
    CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE, TerminateProcess,
};
use windows_sys::core::GUID;

use super::SpawnedTransport;
use crate::args::ServeArgs;
use crate::supervisor::ipc::{ControlIo, SupToWorker};

/// 受保护 DACL：仅创建者（Owner Rights）与 SYSTEM 完全控制，禁止继承父对象宽松 ACE。
pub const PIPE_SDDL: &str = "D:P(A;;GA;;;OW)(A;;GA;;;SY)";

/// 持有 Job Object 与命名停止事件；关闭 Job 句柄即由内核级联终止全部 worker。
#[derive(Debug)]
pub struct JobGuard {
    job: HANDLE,
    stop_event: HANDLE,
    pub stop_event_name: String,
}

// SAFETY: Win32 HANDLE 可跨线程移动/关闭（CloseHandle / TerminateProcess 均线程安全）。
unsafe impl Send for JobGuard {}
unsafe impl Sync for JobGuard {}

impl Drop for JobGuard {
    fn drop(&mut self) {
        unsafe {
            if !self.stop_event.is_null() {
                CloseHandle(self.stop_event);
            }
            if !self.job.is_null() {
                CloseHandle(self.job);
            }
        }
    }
}

struct SddlGuard(PSECURITY_DESCRIPTOR);
impl Drop for SddlGuard {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0 as *mut c_void) };
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn new_guid() -> io::Result<GUID> {
    let mut g = GUID::default();
    let hr = unsafe { CoCreateGuid(&mut g) };
    if hr < 0 {
        Err(io::Error::from_raw_os_error(hr))
    } else {
        Ok(g)
    }
}

fn guid_hex(g: &GUID) -> String {
    // GUID 为 16 字节纯数据布局；此处仅作唯一标识，无需字段大小端语义。
    let b: [u8; 16] = unsafe { std::mem::transmute(*g) };
    let mut out = String::with_capacity(36);
    for (i, byte) in b.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

pub fn pipe_name(g: &GUID) -> String {
    format!(r"\\.\pipe\oj-sup-{}", guid_hex(g))
}

fn pipe_security() -> io::Result<(SddlGuard, SECURITY_ATTRIBUTES)> {
    let sddl = wide(PIPE_SDDL);
    let mut psd: PSECURITY_DESCRIPTOR = null_mut();
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut psd,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let guard = SddlGuard(psd);
    Ok((
        guard,
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: psd as *mut c_void,
            bInheritHandle: 0,
        },
    ))
}

pub fn is_worker_env() -> bool {
    std::env::var_os("OJ_SUPERVISOR_PIPE").is_some()
}

/// 创建受限 DACL 的单次服务端管道，spawn worker 后经 `WSADuplicateSocketW` 导出监听 socket。
pub fn spawn_transport(
    args: &ServeArgs,
    listener: &tokio::net::TcpListener,
) -> io::Result<SpawnedTransport> {
    let guid = new_guid()?;
    let name = pipe_name(&guid);
    let name_w = wide(&name);
    let (_sddl, sa) = pipe_security()?;
    let raw = unsafe {
        CreateNamedPipeW(
            name_w.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            65536,
            65536,
            0,
            &sa,
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let server = unsafe { NamedPipeServer::from_raw_handle(raw as *mut c_void) }?;
    let mut cmd = build_command(args, &name)?;
    let child = cmd.spawn()?;
    let pid = child.id().expect("spawned child pid");
    Ok(SpawnedTransport {
        child,
        pid,
        ctrl: None,
        pending_pipe: Some(server),
        listen_socket: listener.as_raw_socket() as usize,
    })
}

/// 将子进程纳入 `KILL_ON_JOB_CLOSE` Job Object，并创建命名停止事件。
pub fn assign_job(pid: u32) -> io::Result<JobGuard> {
    let job = unsafe { CreateJobObjectW(null(), null()) };
    if job.is_null() {
        return Err(io::Error::last_os_error());
    }
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let ok = unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &limits as *const _ as *const c_void,
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        let err = io::Error::last_os_error();
        unsafe { CloseHandle(job) };
        return Err(err);
    }
    let proc = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) };
    if proc.is_null() {
        let err = io::Error::last_os_error();
        unsafe { CloseHandle(job) };
        return Err(err);
    }
    let assigned = unsafe { AssignProcessToJobObject(job, proc) };
    unsafe { CloseHandle(proc) };
    if assigned == 0 {
        let err = io::Error::last_os_error();
        unsafe { CloseHandle(job) };
        return Err(err);
    }
    let (_sddl, sa) = match pipe_security() {
        Ok(v) => v,
        Err(e) => {
            unsafe { CloseHandle(job) };
            return Err(e);
        }
    };
    let guid = new_guid()?;
    let stop_event_name = format!(r"Local\oj-sup-stop-{}", guid_hex(&guid));
    let ev_name = wide(&stop_event_name);
    let stop_event = unsafe { CreateEventW(&sa, 1, 0, ev_name.as_ptr()) };
    if stop_event.is_null() {
        let err = io::Error::last_os_error();
        unsafe { CloseHandle(job) };
        return Err(err);
    }
    Ok(JobGuard {
        job,
        stop_event,
        stop_event_name,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn make_init(
    _listener: &tokio::net::TcpListener,
    worker_index: usize,
    generation: u64,
    dsn_mode: bool,
    config_dir: &Path,
    top: &Value,
    transport: &SpawnedTransport,
    job: &JobGuard,
) -> io::Result<SupToWorker> {
    let proto = export_socket(transport.listen_socket as SOCKET, transport.pid)?;
    Ok(SupToWorker::Init {
        listen_proto: proto,
        stop_event: job.stop_event_name.clone(),
        worker_index,
        generation,
        dsn_mode,
        config_dir: config_dir.display().to_string(),
        top: top.clone(),
    })
}

fn ensure_winsock() -> io::Result<()> {
    // worker 首个 Winsock 调用可能是 adopt_listener 的 WSASocketW（此前只开过命名管道，
    // 未经 std::net 触发 WSAStartup 会报 WSANOTINITIALISED 10093）。引用计数，进程退出回收。
    let mut data: WSADATA = unsafe { zeroed() };
    let rc = unsafe { WSAStartup(0x0202, &mut data) };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc));
    }
    Ok(())
}

fn export_socket(sock: SOCKET, child_pid: u32) -> io::Result<Vec<u8>> {
    ensure_winsock()?;
    let mut info: WSAPROTOCOL_INFOW = unsafe { zeroed() };
    let rc = unsafe { WSADuplicateSocketW(sock, child_pid, &mut info) };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc));
    }
    let bytes = unsafe {
        std::slice::from_raw_parts(
            &info as *const WSAPROTOCOL_INFOW as *const u8,
            size_of::<WSAPROTOCOL_INFOW>(),
        )
    };
    Ok(bytes.to_vec())
}

fn build_command(args: &ServeArgs, pipe_name: &str) -> io::Result<tokio::process::Command> {
    let exe = std::env::current_exe()?;
    let mut cmd = tokio::process::Command::new(exe);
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
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .env("OJ_SUPERVISOR_PIPE", pipe_name);
    Ok(cmd)
}

pub fn adopt_control() -> io::Result<Box<dyn ControlIo>> {
    let name = std::env::var("OJ_SUPERVISOR_PIPE")
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "missing OJ_SUPERVISOR_PIPE"))?;
    let client = ClientOptions::new().open(&name)?;
    Ok(Box::new(client))
}

pub fn adopt_listener(init: &SupToWorker) -> io::Result<tokio::net::TcpListener> {
    let SupToWorker::Init { listen_proto, .. } = init else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected init frame",
        ));
    };
    if listen_proto.len() != size_of::<WSAPROTOCOL_INFOW>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bad WSAPROTOCOL_INFOW length",
        ));
    }
    let mut info: WSAPROTOCOL_INFOW = unsafe { zeroed() };
    unsafe {
        std::ptr::copy_nonoverlapping(
            listen_proto.as_ptr(),
            &mut info as *mut WSAPROTOCOL_INFOW as *mut u8,
            listen_proto.len(),
        );
    }
    ensure_winsock()?;
    let sock = unsafe {
        WSASocketW(
            FROM_PROTOCOL_INFO,
            FROM_PROTOCOL_INFO,
            FROM_PROTOCOL_INFO,
            &info,
            0,
            WSA_FLAG_NO_HANDLE_INHERIT,
        )
    };
    if sock == INVALID_SOCKET {
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    let std_l = unsafe { std::net::TcpListener::from_raw_socket(sock as RawSocket) };
    std_l.set_nonblocking(true)?;
    tokio::net::TcpListener::from_std(std_l)
}

pub fn kill_pid(pid: u32) {
    unsafe {
        let proc = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !proc.is_null() {
            TerminateProcess(proc, 1);
            CloseHandle(proc);
        }
    }
}
