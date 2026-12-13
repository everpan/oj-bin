//! 监督者 ↔ worker 控制通道：4 字节大端长度前缀 + JSON 帧（上限 16 MiB）。

use std::io;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Mutex;

pub const MAX_FRAME_BYTES: u32 = 16 * 1024 * 1024;

pub trait ControlIo: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> ControlIo for T {}

pub type ControlWriter = Arc<Mutex<Box<dyn AsyncWrite + Unpin + Send>>>;

pub fn writer_arc<W: AsyncWrite + Unpin + Send + 'static>(w: W) -> ControlWriter {
    Arc::new(Mutex::new(Box::new(w)))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerToSup {
    Ready {
        generation: u64,
    },
    Apply {
        req_id: u64,
        patch: Vec<(String, Option<Value>)>,
        actor: String,
        #[serde(default)]
        force: bool,
    },
    TasksStopped,
    QueryMeta {
        req_id: u64,
    },
    /// `_system/config` CRUD（Task 9）：worker 把 serve 侧 ConfigOp 转发 supervisor。
    ConfigOp {
        req_id: u64,
        op: serve::reload::ConfigOp,
    },
    /// 非 Leader worker 的 `/tasks*` 转发（Task 9）：supervisor 中继给 0 号槽。
    TasksCall {
        req_id: u64,
        /// `{method, path, headers, body}`（headers = 小写名 JSON map，body = 原文）。
        req: Value,
    },
    /// 0 号槽本地执行后的应答（supervisor 据此中继回原 worker）。
    TasksResp {
        req_id: u64,
        status: u16,
        body: Value,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SupToWorker {
    Init {
        #[cfg(unix)]
        listen_fd: i32,
        /// `WSADuplicateSocketW` 导出的 `WSAPROTOCOL_INFOW` 原始字节（仅 Windows）。
        #[cfg(windows)]
        listen_proto: Vec<u8>,
        /// 每 worker 命名停止事件名（仅 Windows）。
        #[cfg(windows)]
        stop_event: String,
        worker_index: usize,
        generation: u64,
        dsn_mode: bool,
        config_dir: String,
        top: Value,
    },
    OpenTasks,
    StopTasks,
    Commit {
        value_doc: Value,
        pending_cleared: bool,
    },
    ApplyResp {
        req_id: u64,
        status: u16,
        body: Value,
    },
    /// ConfigOp 应答（`{code,msg,data}` 已在 supervisor 组好，body 为 data 部分）。
    ConfigResp {
        req_id: u64,
        status: u16,
        body: Value,
    },
    Drain,
    QueryMetaResp(Value),
    /// `/tasks*` 中继到 0 号槽（Task 9）：Value = `{req_id, method, path, headers, body}`。
    TasksProxy(Value),
    /// tasks 转发的原路应答（发回发起 worker）。
    TasksResp {
        req_id: u64,
        status: u16,
        body: Value,
    },
}

pub async fn write_frame<W: AsyncWrite + Unpin + ?Sized>(
    w: &mut W,
    v: &impl Serialize,
) -> io::Result<()> {
    let body = serde_json::to_vec(v).map_err(io::Error::other)?;
    if body.len() > MAX_FRAME_BYTES as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ipc frame too large",
        ));
    }
    w.write_all(&(body.len() as u32).to_be_bytes()).await?;
    w.write_all(&body).await?;
    w.flush().await
}

pub async fn read_frame<R: AsyncRead + Unpin + ?Sized, T: DeserializeOwned>(
    r: &mut R,
) -> io::Result<T> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf);
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ipc frame too large",
        ));
    }
    let mut buf = vec![0u8; len as usize];
    r.read_exact(&mut buf).await?;
    serde_json::from_slice(&buf).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn given_two_frames_when_written_and_read_then_decoded_in_order() {
        // Given: 内存双工管道与两条消息
        let (mut a, mut b) = tokio::io::duplex(4096);
        write_frame(
            &mut a,
            &serde_json::json!({"type": "ready", "generation": 1}),
        )
        .await
        .unwrap();
        write_frame(&mut a, &serde_json::json!({"type": "drain"}))
            .await
            .unwrap();

        // When: 对端依次读取
        let f1: serde_json::Value = read_frame(&mut b).await.unwrap();
        let f2: serde_json::Value = read_frame(&mut b).await.unwrap();

        // Then: 顺序与内容一致
        assert_eq!(f1, serde_json::json!({"type": "ready", "generation": 1}));
        assert_eq!(f2, serde_json::json!({"type": "drain"}));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn given_truncated_or_oversized_frame_when_read_then_error_without_hang() {
        // Given: 声明 100 字节但只写了 3 字节即 EOF
        let (mut a, mut b) = tokio::io::duplex(1024);
        a.write_all(&100u32.to_be_bytes()).await.unwrap();
        a.write_all(b"abc").await.unwrap();
        drop(a);
        // When / Then: 截断立即报错
        assert!(read_frame::<_, serde_json::Value>(&mut b).await.is_err());

        // Given: 声明长度超过 16 MiB
        let (mut c, mut d) = tokio::io::duplex(64);
        c.write_all(&(MAX_FRAME_BYTES + 1).to_be_bytes())
            .await
            .unwrap();
        // When / Then: 立即拒绝，不分配大缓冲
        assert!(read_frame::<_, serde_json::Value>(&mut d).await.is_err());
    }
}
