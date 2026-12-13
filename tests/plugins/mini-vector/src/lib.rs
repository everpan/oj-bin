//! vector 网关 e2e 夹具：轴名 "vector" 经宿主 `vector:` 段收编（不进 `axis()`
//! 公开面，只可经 `vector.*` 网关触达）。泛型轴，单 `call` 入口分派五 op：
//! - `createCollection` → 登记 collection 维度/metric，回 echo；
//! - `upsert` → 校验 collection 存在 + 向量维度一致，回 upserted 数；
//! - `search` → 校验维度一致，回固定 top 结果 + echo topK/includeMetadata；
//! - `migrate` → 返回稳定 ticket + total，登记进度（pending）；
//! - `progress` → 按调用次数推进 processed（pending→running→done），回契约形状。
//!
//! 进程内状态用 Mutex（同步 ready_ok/ready_err，不依赖 tokio）。

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use oj_plugin_ffi::{FfiFuture, HostContext, RArc, RResult, RString, oj_plugin_entry};
use serde_json::Value;

/// collection 名 → 维度（simulate 后端 schema）。
static COLLECTIONS: LazyLock<Mutex<HashMap<String, usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// ticket → (processed, total)，进度每查一次推进 25。
static PROGRESS: LazyLock<Mutex<HashMap<String, (u64, u64)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn obj(args: RString) -> Value {
    serde_json::from_slice(args[..].as_bytes()).unwrap_or(Value::Null)
}

fn ok(v: Value) -> FfiFuture {
    oj_plugin_ffi::ready_ok(v.to_string().into_bytes())
}

fn err(msg: impl Into<String>) -> FfiFuture {
    oj_plugin_ffi::ready_err(msg.into())
}

fn create_collection(o: &Value) -> FfiFuture {
    let name = o.get("name").and_then(Value::as_str).unwrap_or("");
    let dimension = o.get("dimension").and_then(Value::as_u64).unwrap_or(0);
    let metric = o.get("metric").and_then(Value::as_str).unwrap_or("cosine");
    if name.is_empty() || dimension == 0 {
        return err("mini-vector: createCollection needs name + dimension");
    }
    COLLECTIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(name.to_string(), dimension as usize);
    ok(serde_json::json!({
        "created": true, "name": name, "dimension": dimension, "metric": metric,
    }))
}

fn check_dimension(collection: &str, got: usize) -> Result<usize, FfiFuture> {
    let dim = COLLECTIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(collection)
        .copied();
    match dim {
        None => Err(err(format!(
            "mini-vector: collection {collection:?} not found"
        ))),
        Some(d) if d != got => Err(err(format!(
            "mini-vector: dimension mismatch for {collection:?}: want {d}, got {got}"
        ))),
        Some(d) => Ok(d),
    }
}

fn upsert(o: &Value) -> FfiFuture {
    let collection = o.get("collection").and_then(Value::as_str).unwrap_or("");
    let vectors = o.get("vectors").and_then(Value::as_array);
    let Some(vectors) = vectors else {
        return err("mini-vector: upsert needs vectors array");
    };
    // 取首条向量的维度做一致性校验（夹具简化：全批同维）。
    let first_dim = vectors
        .first()
        .and_then(|v| v.get("vector").and_then(Value::as_array).map(Vec::len))
        .unwrap_or(0);
    if let Err(e) = check_dimension(collection, first_dim) {
        return e;
    }
    ok(serde_json::json!({ "collection": collection, "upserted": vectors.len() }))
}

fn search(o: &Value) -> FfiFuture {
    let collection = o.get("collection").and_then(Value::as_str).unwrap_or("");
    let vector = o.get("vector").and_then(Value::as_array);
    let Some(vector) = vector else {
        return err("mini-vector: search needs vector array");
    };
    if let Err(e) = check_dimension(collection, vector.len()) {
        return e;
    }
    let top_k = o.get("topK").and_then(Value::as_u64).unwrap_or(10);
    let include_metadata = o
        .get("includeMetadata")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    ok(serde_json::json!({
        "collection": collection,
        "results": [{ "id": "v-1", "score": 0.9, "metadata": if include_metadata { Value::String("m".into()) } else { Value::Null } }],
        "topK": top_k,
        "includeMetadata": include_metadata,
    }))
}

fn migrate(o: &Value) -> FfiFuture {
    let collection = o.get("collection").and_then(Value::as_str).unwrap_or("");
    let dimension = o.get("dimension").and_then(Value::as_u64).unwrap_or(0) as usize;
    if let Err(e) = check_dimension(collection, dimension) {
        return e;
    }
    let ticket = format!("vt-{collection}-{dimension}");
    let total = 100u64;
    PROGRESS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(ticket.clone(), (0, total));
    ok(serde_json::json!({ "ticket": ticket, "total": total }))
}

fn progress(o: &Value) -> FfiFuture {
    let Some(ticket) = o.get("ticket").and_then(Value::as_str) else {
        return err("mini-vector: progress needs ticket");
    };
    let mut g = PROGRESS.lock().unwrap_or_else(|e| e.into_inner());
    let Some((processed, total)) = g.get_mut(ticket) else {
        return err(format!("mini-vector: unknown ticket {ticket:?}"));
    };
    *processed = (*processed + 25).min(*total);
    let state = if *processed == 0 {
        "pending"
    } else if *processed < *total {
        "running"
    } else {
        "done"
    };
    ok(serde_json::json!({ "state": state, "processed": *processed, "total": *total }))
}

extern "C" fn call(op: RString, args: RString) -> FfiFuture {
    oj_plugin_ffi::catch_future(|| {
        let o = obj(args);
        match &op[..] {
            "createCollection" => create_collection(&o),
            "upsert" => upsert(&o),
            "search" => search(&o),
            "migrate" => migrate(&o),
            "progress" => progress(&o),
            other => err(format!("mini-vector: unknown op '{other}'")),
        }
    })
}

static VT: oj_plugin_ffi::GenericVtable = oj_plugin_ffi::GenericVtable { call };

fn init(
    _host: RArc<HostContext>,
    _cfg: RString,
) -> RResult<oj_plugin_ffi::PluginDescriptor, RString> {
    RResult::Ok(oj_plugin_ffi::PluginDescriptor {
        name: RString::from("mini-vector"),
        semver: RString::from(env!("CARGO_PKG_VERSION")),
        abi_version: oj_plugin_ffi::ABI_VERSION,
        fingerprint: RString::from(oj_plugin_ffi::HOST_FINGERPRINT),
        desc: RString::from("vector 网关 e2e 夹具（泛型轴 vector，五 op）"),
    })
}

oj_plugin_entry!(init, generic(vector) => &VT);
