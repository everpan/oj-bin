//! REQ-HNSW `vector.*` 网关（v0.1.159，D1=A：predict 式特权网关 + 泛型轴插件）。
//!
//! 职责分层（依赖 spike 结论：核心依赖树无 HNSW/vector crate，核心不内嵌算法）：
//! - **本模块（校验核 + 网关）**：collection 白名单（fail-closed）、维度/数量上限、
//!   metric 合法性、进度票据注册表——纯函数供 op 与测试复用；
//! - **后端**：泛型轴插件（部署侧自备 pgvector / 外部服务 / 内存实现）——HNSW 算法与
//!   数据面归插件，核心不碰向量内存；引擎轴经 `cfg.vector.axis` **收编**，不经公开
//!   `axis()`（特权旁路封堵，同 predict）；
//! - **进度**：`migrate` 返回 ticket 立即交付（不占宿主超时窗口），`progress(ticket)`
//!   走网关读回；进程级注册表跨 Bridge 共享（装配期 Arc 注入）。
//!
//! 红线：collection 名只做白名单匹配，**绝不拼进 SQL 标识符**；维度/数量上限 fail-loud。

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use deno_core::{OpState, op2};
use deno_error::JsErrorBox;
use serde::{Deserialize, Serialize};

use super::StableState;
use super::generic_axis;

const CODE_ENGINE: &str = "OJ_VECTOR";
const CODE_SCOPE: &str = "OJ_VECTOR_SCOPE";
const CODE_DIM: &str = "OJ_VECTOR_DIM";

fn default_axis() -> String {
    "vector".to_string()
}
fn default_max_dimension() -> usize {
    4096
}
fn default_max_vectors() -> usize {
    1_000_000
}

/// config `vector:` 段（全部字段 serde default——段缺席 = 网关存在但白名单空 = 全拒，fail-closed）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VectorSection {
    /// 收编的后端泛型轴名（不进 `axis()` 公开面）。默认 "vector"。
    #[serde(default = "default_axis")]
    pub axis: String,
    /// collection 名白名单（空 = 一切 collection 被拒，fail-closed）。
    #[serde(default)]
    pub collections: Vec<String>,
    /// 单向量最大维度（OOM 保护；0 = 用默认）。
    #[serde(default = "default_max_dimension")]
    pub max_dimension: usize,
    /// 单 collection 最大向量数（OOM 保护；0 = 用默认）。
    #[serde(default = "default_max_vectors")]
    pub max_vectors: usize,
}

impl Default for VectorSection {
    fn default() -> Self {
        Self {
            axis: default_axis(),
            collections: Vec::new(),
            max_dimension: default_max_dimension(),
            max_vectors: default_max_vectors(),
        }
    }
}

/// 进度状态（wire 为小写字符串）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProgressState {
    Pending,
    Running,
    Done,
    Failed,
}

/// 进度票据快照。
#[derive(Debug, Clone, Serialize)]
pub struct Progress {
    pub state: ProgressState,
    pub processed: u64,
    pub total: u64,
}

/// 票据容量上界：长跑进程频繁 migrate 时淘汰最老 ticket（同 predict CancelledTicketRegistry）。
pub(crate) const MAX_TRACKED_TICKETS: usize = 4096;

#[derive(Default)]
struct ProgressInner {
    entries: HashMap<String, Progress>,
    order: VecDeque<String>,
}

/// 进程级进度注册表（装配期 Arc 注入，跨 Bridge 同源；壳不可变、内部 Mutex 可变）。
#[derive(Default)]
pub struct VectorProgressRegistry {
    inner: Mutex<ProgressInner>,
}

impl VectorProgressRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// migrate 发起时登记票据（pending）。
    pub fn start(&self, ticket: &str, total: u64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.entries.contains_key(ticket) {
            return;
        }
        if g.order.len() >= MAX_TRACKED_TICKETS
            && let Some(old) = g.order.pop_front()
        {
            g.entries.remove(&old);
        }
        g.entries.insert(
            ticket.to_string(),
            Progress {
                state: ProgressState::Pending,
                processed: 0,
                total,
            },
        );
        g.order.push_back(ticket.to_string());
    }

    /// 更新进度（插件上报 progress 时经网关落入）。
    pub fn update(&self, ticket: &str, processed: u64, total: u64, state: ProgressState) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = g.entries.get_mut(ticket) {
            p.processed = processed;
            p.total = total;
            p.state = state;
        }
    }

    pub fn snapshot(&self, ticket: &str) -> Option<Progress> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.entries.get(ticket).cloned()
    }

    pub fn forget(&self, ticket: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.entries.remove(ticket);
    }
}

/// collection 白名单（fail-closed；精确串匹配，不拼 SQL）。
pub fn validate_collection(name: &str, allowed: &[String]) -> Result<(), Vec<String>> {
    if allowed.iter().any(|a| a == name) {
        Ok(())
    } else {
        Err(vec![name.to_string()])
    }
}

/// 维度上限（0 维度拒绝；超 max 拒绝）。
pub fn validate_dimension(dimension: usize, max: usize) -> Result<(), usize> {
    if dimension == 0 || dimension > max {
        Err(dimension)
    } else {
        Ok(())
    }
}

/// metric 白名单（cosine / l2 / ip）。
pub fn validate_metric(metric: &str) -> Result<(), String> {
    if matches!(metric, "cosine" | "l2" | "ip") {
        Ok(())
    } else {
        Err(metric.to_string())
    }
}

fn structured(code: &'static str, msg: String, data: serde_json::Value) -> JsErrorBox {
    super::db_error::structured_js_error(code, msg, data)
}

fn engine(st: &Arc<StableState>) -> Result<&'static oj_plugin_ffi::GenericVtable, JsErrorBox> {
    st.vector_axes
        .get(&st.vector_section.axis)
        .map(|h| h.vt)
        .ok_or_else(|| {
            structured(
                CODE_ENGINE,
                "vector backend plugin not assembled (install a contract-compatible vector axis; axis is gateway-reserved and not reachable via axis())".to_string(),
                serde_json::json!({}),
            )
        })
}

fn parse_args<T: serde::de::DeserializeOwned>(payload: &str, op: &str) -> Result<T, JsErrorBox> {
    serde_json::from_str(payload).map_err(|e| {
        structured(
            CODE_ENGINE,
            format!("vector.{op}: bad payload ({e})"),
            serde_json::json!({}),
        )
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateCollectionArgs {
    name: String,
    dimension: usize,
    #[serde(default)]
    metric: Option<String>,
}

#[op2]
#[serde]
pub async fn op_vector_create_collection(
    state: Rc<RefCell<OpState>>,
    #[string] payload: String,
) -> Result<serde_json::Value, JsErrorBox> {
    let st = {
        let s = state.borrow();
        s.borrow::<Arc<StableState>>().clone()
    };
    let args: CreateCollectionArgs = parse_args(&payload, "createCollection")?;
    if let Err(violations) = validate_collection(&args.name, &st.vector_section.collections) {
        return Err(structured(
            CODE_SCOPE,
            format!(
                "vector.createCollection: collection not in policy.collections (violations: {violations:?}); fail-closed"
            ),
            serde_json::json!({ "violations": violations }),
        ));
    }
    if let Err(dim) = validate_dimension(args.dimension, st.vector_section.max_dimension) {
        return Err(structured(
            CODE_DIM,
            format!(
                "vector.createCollection: dimension {dim} out of bounds (1..={})",
                st.vector_section.max_dimension
            ),
            serde_json::json!({ "dimension": dim, "max": st.vector_section.max_dimension }),
        ));
    }
    let metric = args.metric.unwrap_or_else(|| "cosine".to_string());
    if let Err(bad) = validate_metric(&metric) {
        return Err(structured(
            CODE_DIM,
            format!("vector.createCollection: unsupported metric {bad:?} (want cosine|l2|ip)"),
            serde_json::json!({ "metric": bad }),
        ));
    }
    let vt = engine(&st)?;
    let args = serde_json::json!({
        "name": args.name, "dimension": args.dimension, "metric": metric,
    });
    generic_axis::call_axis(vt, "createCollection", &args.to_string()).await
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpsertArgs {
    collection: String,
    vectors: Vec<serde_json::Value>,
}

#[op2]
#[serde]
pub async fn op_vector_upsert(
    state: Rc<RefCell<OpState>>,
    #[string] payload: String,
) -> Result<serde_json::Value, JsErrorBox> {
    let st = {
        let s = state.borrow();
        s.borrow::<Arc<StableState>>().clone()
    };
    let args: UpsertArgs = parse_args(&payload, "upsert")?;
    if let Err(violations) = validate_collection(&args.collection, &st.vector_section.collections) {
        return Err(structured(
            CODE_SCOPE,
            format!(
                "vector.upsert: collection not in policy.collections (violations: {violations:?}); fail-closed"
            ),
            serde_json::json!({ "violations": violations }),
        ));
    }
    if args.vectors.is_empty() || args.vectors.len() > st.vector_section.max_vectors {
        return Err(structured(
            CODE_DIM,
            format!(
                "vector.upsert: vector count {} out of bounds (1..={})",
                args.vectors.len(),
                st.vector_section.max_vectors
            ),
            serde_json::json!({ "count": args.vectors.len(), "max": st.vector_section.max_vectors }),
        ));
    }
    let vt = engine(&st)?;
    let args = serde_json::json!({ "collection": args.collection, "vectors": args.vectors });
    generic_axis::call_axis(vt, "upsert", &args.to_string()).await
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchArgs {
    collection: String,
    vector: Vec<f64>,
    #[serde(default = "default_top_k")]
    top_k: usize,
    #[serde(default)]
    filter: Option<serde_json::Value>,
    #[serde(default)]
    include_metadata: bool,
}

fn default_top_k() -> usize {
    10
}

#[op2]
#[serde]
pub async fn op_vector_search(
    state: Rc<RefCell<OpState>>,
    #[string] payload: String,
) -> Result<serde_json::Value, JsErrorBox> {
    let st = {
        let s = state.borrow();
        s.borrow::<Arc<StableState>>().clone()
    };
    let args: SearchArgs = parse_args(&payload, "search")?;
    if let Err(violations) = validate_collection(&args.collection, &st.vector_section.collections) {
        return Err(structured(
            CODE_SCOPE,
            format!(
                "vector.search: collection not in policy.collections (violations: {violations:?}); fail-closed"
            ),
            serde_json::json!({ "violations": violations }),
        ));
    }
    if args.vector.is_empty() || args.vector.len() > st.vector_section.max_dimension {
        return Err(structured(
            CODE_DIM,
            format!(
                "vector.search: query dimension {} out of bounds (1..={})",
                args.vector.len(),
                st.vector_section.max_dimension
            ),
            serde_json::json!({
                "dimension": args.vector.len(), "max": st.vector_section.max_dimension
            }),
        ));
    }
    let vt = engine(&st)?;
    let args = serde_json::json!({
        "collection": args.collection,
        "vector": args.vector,
        "topK": args.top_k,
        "filter": args.filter,
        "includeMetadata": args.include_metadata,
    });
    generic_axis::call_axis(vt, "search", &args.to_string()).await
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MigrateArgs {
    collection: String,
    dimension: usize,
    #[serde(default)]
    rebuild_index: bool,
}

#[op2]
#[serde]
pub async fn op_vector_migrate(
    state: Rc<RefCell<OpState>>,
    #[string] payload: String,
) -> Result<serde_json::Value, JsErrorBox> {
    let st = {
        let s = state.borrow();
        s.borrow::<Arc<StableState>>().clone()
    };
    let args: MigrateArgs = parse_args(&payload, "migrate")?;
    if let Err(violations) = validate_collection(&args.collection, &st.vector_section.collections) {
        return Err(structured(
            CODE_SCOPE,
            format!(
                "vector.migrate: collection not in policy.collections (violations: {violations:?}); fail-closed"
            ),
            serde_json::json!({ "violations": violations }),
        ));
    }
    if let Err(dim) = validate_dimension(args.dimension, st.vector_section.max_dimension) {
        return Err(structured(
            CODE_DIM,
            format!(
                "vector.migrate: dimension {dim} out of bounds (1..={})",
                st.vector_section.max_dimension
            ),
            serde_json::json!({ "dimension": dim, "max": st.vector_section.max_dimension }),
        ));
    }
    let vt = engine(&st)?;
    let args = serde_json::json!({
        "collection": args.collection,
        "dimension": args.dimension,
        "rebuildIndex": args.rebuild_index,
    });
    let out = generic_axis::call_axis(vt, "migrate", &args.to_string()).await?;
    // ticket 可由插件回显，也可由网关生成（插件未回显时兜底）。
    let ticket = out
        .get("ticket")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("vt-{:016x}", super::predict::random_u64()));
    let total = out
        .get("total")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    st.vector_progress.start(&ticket, total);
    Ok(serde_json::json!({ "ticket": ticket, "total": total }))
}

/// 把插件上报的进度字符串解析为网关 ProgressState（契约外值 fail-loud）。
fn parse_progress_state(s: &str) -> Result<ProgressState, String> {
    match s {
        "pending" => Ok(ProgressState::Pending),
        "running" => Ok(ProgressState::Running),
        "done" => Ok(ProgressState::Done),
        "failed" => Ok(ProgressState::Failed),
        other => Err(other.to_string()),
    }
}

/// `progress(ticket)`：网关先 fail-closed 校验票据已知，再**委托插件读回**当前进度
/// （插件是长任务执行方、持有真实进度；GenericVtable 单向 call，网关按需轮询），
/// 落入进程级注册表后回包。未知票据无需触达引擎即拒。
#[op2]
#[serde]
pub async fn op_vector_progress(
    state: Rc<RefCell<OpState>>,
    #[string] ticket: String,
) -> Result<serde_json::Value, JsErrorBox> {
    let st = {
        let s = state.borrow();
        s.borrow::<Arc<StableState>>().clone()
    };
    if st.vector_progress.snapshot(&ticket).is_none() {
        return Err(structured(
            CODE_ENGINE,
            format!("vector.progress: unknown ticket {ticket:?}"),
            serde_json::json!({}),
        ));
    }
    let vt = engine(&st)?;
    let args = serde_json::json!({ "ticket": ticket });
    let out = generic_axis::call_axis(vt, "progress", &args.to_string()).await?;
    let state_str = out
        .get("state")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("pending");
    let ps = parse_progress_state(state_str).map_err(|bad| {
        structured(
            CODE_ENGINE,
            format!("vector.progress: plugin reported unknown state {bad:?} (want pending|running|done|failed)"),
            serde_json::json!({ "state": bad }),
        )
    })?;
    let processed = out
        .get("processed")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let total = out
        .get("total")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    st.vector_progress.update(&ticket, processed, total, ps);
    Ok(
        serde_json::to_value(st.vector_progress.snapshot(&ticket).unwrap())
            .unwrap_or(serde_json::Value::Null),
    )
}

#[cfg(test)]
#[path = "vector_cov_tests.rs"]
mod cov_tests;

#[cfg(test)]
#[path = "vector_cov7_tests.rs"]
mod cov7;
