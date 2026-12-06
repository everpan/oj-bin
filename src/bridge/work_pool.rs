//! Worker isolate 数据平面（P0）：载荷/错误信封冻结形状 + slab 字节预算 + 接收缓冲。
//! 纯 Rust 无 V8；WorkerManager（Task 2）与 JS ops（Task 3）只消费本模块签名。

use serde_json::Value;
use slab::Slab;
use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard};

/// 工单载荷：JSON 主体 + 可选二进制附件（worker 入参与回包同形）。
#[derive(Debug, Clone, PartialEq)]
pub struct WorkPayload {
    pub json: Value,
    pub bytes: Option<Vec<u8>>,
}

/// 回包与载荷同形（名字冻结给 Task 2/3 消费）。
pub type Reply = WorkPayload;

/// 错误类别（信封 kind 字面量冻结，spec §5.1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Handler,
    Budget,
    Oom,
    Crashed,
    Terminated,
    Overweight,
    Busy,
}

impl ErrorKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Handler => "handler",
            Self::Budget => "budget",
            Self::Oom => "oom",
            Self::Crashed => "crashed",
            Self::Terminated => "terminated",
            Self::Overweight => "overweight",
            Self::Busy => "busy",
        }
    }
}

/// 统一错误信封：worker 失败经 complete/take 流回调用方。
#[derive(Debug, Clone, PartialEq)]
pub struct ErrorEnvelope {
    pub kind: ErrorKind,
    pub message: String,
    pub data: Option<Value>,
}

impl ErrorEnvelope {
    /// JS 面形状（冻结）：`{error:true,kind,message,data?}`——data 缺省时省键，
    /// 让 JS 侧 `!("data" in err)` 可判空。
    pub fn to_js(&self) -> Value {
        let mut v = serde_json::json!({
            "error": true,
            "kind": self.kind.as_str(),
            "message": self.message,
        });
        if let Some(d) = &self.data {
            v["data"] = d.clone();
        }
        v
    }
}

/// 载荷字节数单一事实（json 序列化长度 + bytes 长度）：slab 记账与入口闸共用，
/// 两处各算一套必然漂移。
pub fn payload_len(p: &WorkPayload) -> u64 {
    // Value 序列化不失败；防御性按 0 计，不夸大不缩小预算口径。
    let json_len = serde_json::to_vec(&p.json)
        .map(|v| v.len() as u64)
        .unwrap_or(0);
    let bytes_len = p.bytes.as_ref().map_or(0, |b| b.len() as u64);
    json_len + bytes_len
}

/// 字节预算拒绝：limit = 预算上限；got = 若收下将占用的总字节（含已在账部分）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverBudget {
    pub limit: u64,
    pub got: u64,
}

struct Slot {
    /// 记账中的载荷字节；mark_cancel 即归还清零。
    bytes: u64,
    cancelled: bool,
    result: Option<Result<Reply, ErrorEnvelope>>,
}

#[derive(Default)]
struct SlabInner {
    /// Σ slot.bytes（在账字节）；post/mark_cancel/take 三处维护。
    in_flight: u64,
    slots: Slab<Slot>,
}

/// 工单 slab：seq（= slab 键）→ 条目，in-flight 字节全局受 cap 约束。
/// post 预算判定先于 seq 分配（拒绝即零痕迹）；取消的条目迟到 complete 不复活。
pub struct WorkSlab {
    cap_bytes: u64,
    inner: Mutex<SlabInner>,
}

impl WorkSlab {
    pub fn with_cap(cap_bytes: u64) -> Self {
        Self {
            cap_bytes,
            inner: Mutex::new(SlabInner::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, SlabInner> {
        // panic=unwind 下毒锁收敛为可恢复，不放大 worker panic。
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn post(&self, payload: &WorkPayload) -> Result<u64, OverBudget> {
        let len = payload_len(payload);
        let mut inner = self.lock();
        let got = inner.in_flight + len;
        if got > self.cap_bytes {
            return Err(OverBudget {
                limit: self.cap_bytes,
                got,
            });
        }
        // 预算通过才分配 seq——拒绝路径零痕迹。
        inner.in_flight = got;
        let seq = inner.slots.insert(Slot {
            bytes: len,
            cancelled: false,
            result: None,
        });
        Ok(seq as u64)
    }

    /// 置取消位并归还记账字节；条目残骸由 complete/take 顺路收殓。
    pub fn mark_cancel(&self, seq: u64) {
        let mut inner = self.lock();
        let released = inner.slots.get_mut(seq as usize).map(|slot| {
            slot.cancelled = true;
            std::mem::take(&mut slot.bytes)
        });
        if let Some(b) = released {
            inner.in_flight -= b;
        }
    }

    pub fn complete(&self, seq: u64, result: Result<Reply, ErrorEnvelope>) {
        let mut inner = self.lock();
        // 已取消（收殓残骸）/ 已取走（条目不在）= no-op。
        if let Some(slot) = inner.slots.get_mut(seq as usize) {
            if slot.cancelled {
                inner.slots.remove(seq as usize);
            } else {
                slot.result = Some(result);
            }
        }
    }

    pub fn take(&self, seq: u64) -> Option<Result<Reply, ErrorEnvelope>> {
        let mut inner = self.lock();
        let idx = seq as usize;
        let slot = inner.slots.get_mut(idx)?;
        let done = slot.result.take();
        if done.is_none() && !slot.cancelled {
            // 未完成：条目留位（complete 仍可写入），不消费。
            return None;
        }
        let bytes = std::mem::take(&mut slot.bytes);
        inner.in_flight -= bytes;
        inner.slots.remove(idx);
        done
    }

    pub fn poll_done(&self, seq: u64) -> bool {
        self.lock()
            .slots
            .get(seq as usize)
            .is_some_and(|s| s.result.is_some())
    }

    pub fn in_flight_bytes(&self) -> u64 {
        self.lock().in_flight
    }
}

/// Worker → 调用方的结果接收缓冲：字节上限 + close 终态（调用方离场不再收新结果）。
pub struct RecvBuffer {
    cap_bytes: u64,
    inner: Mutex<RecvInner>,
}

struct RecvInner {
    closed: bool,
    /// Σ 队列内载荷字节。
    bytes: u64,
    q: VecDeque<Reply>,
}

impl RecvBuffer {
    pub fn with_cap(cap_bytes: u64) -> Self {
        Self {
            cap_bytes,
            inner: Mutex::new(RecvInner {
                closed: false,
                bytes: 0,
                q: VecDeque::new(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, RecvInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn push(&self, reply: Reply) -> Result<(), OverBudget> {
        let len = payload_len(&reply);
        let mut inner = self.lock();
        let got = inner.bytes + len;
        // closed 按超预算一口拒——调用方离场语义与字节闸同走一条错误通道。
        if inner.closed || got > self.cap_bytes {
            return Err(OverBudget {
                limit: self.cap_bytes,
                got,
            });
        }
        inner.bytes = got;
        inner.q.push_back(reply);
        Ok(())
    }

    pub fn take(&self) -> Option<Reply> {
        let mut inner = self.lock();
        if inner.closed {
            return None;
        }
        let r = inner.q.pop_front()?;
        inner.bytes -= payload_len(&r);
        Some(r)
    }

    pub fn close(&self) {
        let mut inner = self.lock();
        // 离场即弃：take 此后恒 None，滞留结果不留账。
        inner.closed = true;
        inner.q.clear();
        inner.bytes = 0;
    }
}

#[cfg(test)]
#[path = "work_pool_tests.rs"]
mod tests;
