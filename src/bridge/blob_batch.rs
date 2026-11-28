//! blob 批量原语（REQ-D，上游 blob 能力包波次 1；方案 §3.2）。
//!
//! host 侧有界并发循环（复用现有 copy/move/del 契约面，零 ABI 变更）：结果与入参同序、
//! 单项失败不中断、整批性错误中止余项。`shortcut:` s3 原生 Multi-Object Delete 未做
//! （逐项 REST 往返，纯性能；待专用槽位或上传 op JSON 扩展时一并做）。
//!
//! **整批性判据**（错误类别前缀契约见 blob_dynamic/方案 §4，插件侧分类）：
//! `blob:auth:` / `blob:net:` → 中止余项整批报错（error 带已完成前缀长度，moveBatch
//! 中断可续）；`blob:notfound:` / `blob:throttled:` / 无前缀（local 后端/旧插件）→ 单项
//! 失败继续。deleteBatch 保持与 `del` 一致的幂等语义（不存在 = ok:true，R5 裁决）。
//!
//! 错误信封同 blob_dynamic（R11）：`{ok:false,error:{code,message}}`，JS 面抛 `.code`。

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use deno_core::{OpState, op2};
use deno_error::JsErrorBox;
use futures::StreamExt;

use super::blob::BlobBackend;
use super::blob_dynamic::envelope_err;
use super::{ReqState, StableState};

/// 单次批量上限（REQ §3.2 二选一口径：超限报参数错误，不自动切批——桥内自动切批
/// 是无界工作量事故配方，架构评审 R4）。
pub const MAX_ITEMS: usize = 1000;
/// 批内并行度：默认 8，clamp 1..=8（插件 2-worker runtime 下更高全是排队，旋钮不虚标——
/// 分布式评审意见 9）。
pub const MAX_CONCURRENCY: usize = 8;

/// 单项失败码（前缀 → 码表；无前缀 = `failed` 保守缺省——local 后端的业务错）。
fn item_code(prefixed: &str) -> &'static str {
    if prefixed.starts_with("blob:throttled:") {
        "throttled"
    } else if prefixed.starts_with("blob:notfound:") {
        "not_found"
    } else {
        "failed"
    }
}

/// 单项错误 → `{ok:false,error:{code,message}}` 值（剥类别前缀，保留 detail）。
/// 仅当首 token 是 `blob:<cat>:` 前缀才剥——无前缀错误（local/旧插件）首词是
/// 正文（"permission denied" 剥成 "denied" 就是误删）。
fn item_error(e: &str) -> serde_json::Value {
    let msg = match e.split_once(' ') {
        Some((head, rest)) if head.starts_with("blob:") => rest,
        _ => e,
    };
    serde_json::json!({"ok": false, "error": {"code": item_code(e), "message": msg}})
}

/// 有界并发跑 `n` 个异步项，保序收集逐项结果。
/// 整批性错误（auth/net 前缀）在首个发生处中止余项，Err 带已完成计数。
async fn run_batch<F, Fut>(
    n: usize,
    concurrency: usize,
    f: F,
) -> Result<Vec<Result<(), String>>, String>
where
    F: Fn(usize) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let conc = concurrency.clamp(1, MAX_CONCURRENCY);
    let mut results: Vec<Option<Result<(), String>>> = (0..n).map(|_| None).collect();
    let mut done = 0usize;
    let mut aborted: Option<String> = None;
    {
        let mut stream = futures::stream::iter((0..n).map(|i| (i, f(i))))
            .map(|(i, fut)| async move { (i, fut.await) })
            .buffer_unordered(conc);
        while let Some((i, r)) = stream.next().await {
            match r {
                Ok(()) => {
                    results[i] = Some(Ok(()));
                    done += 1;
                }
                Err(e) if e.starts_with("blob:auth:") || e.starts_with("blob:net:") => {
                    // 整批性：停止拉取新项；在途项完成后自然结束（结果丢弃）。
                    aborted = Some(format!("{e} (aborted after {done} completed items)"));
                    break;
                }
                Err(e) => results[i] = Some(Err(e)),
            }
        }
    }
    if let Some(e) = aborted {
        return Err(e);
    }
    Ok(results.into_iter().map(|r| r.unwrap_or(Ok(()))).collect())
}

/// 批量入参包（后端, 条目数组, 并发度）。
struct BatchInput {
    backend: Arc<dyn BlobBackend>,
    items: Vec<serde_json::Value>,
    concurrency: usize,
}

/// op 入参解析：items JSON + opts `{name?, concurrency?}` + 后端解析 + 上限校验。
/// `what` = deleteBatch/copyBatch/moveBatch（错误文案定位）。
fn parse_batch(
    state: &mut OpState,
    items: &str,
    opts: Option<&str>,
    what: &str,
) -> Result<BatchInput, JsErrorBox> {
    let items: serde_json::Value = serde_json::from_str(items)
        .map_err(|e| JsErrorBox::generic(format!("blob.{what}: bad items JSON: {e}")))?;
    let opts: serde_json::Value = match opts {
        Some(s) => serde_json::from_str(s)
            .map_err(|e| JsErrorBox::generic(format!("blob.{what}: bad opts JSON: {e}")))?,
        None => serde_json::json!({}),
    };
    let arr = items
        .as_array()
        .cloned()
        .ok_or_else(|| JsErrorBox::generic(format!("blob.{what}: items must be an array")))?;
    if arr.is_empty() {
        return Err(JsErrorBox::generic(format!(
            "blob.{what}: items must be a non-empty array"
        )));
    }
    if arr.len() > MAX_ITEMS {
        return Err(JsErrorBox::generic(format!(
            "blob.{what}: {} items exceeds the {MAX_ITEMS} limit (page the input instead)",
            arr.len()
        )));
    }
    let name = opts["name"].as_str().unwrap_or("default").to_string();
    let conc = opts["concurrency"]
        .as_u64()
        .map(|v| v as usize)
        .unwrap_or(MAX_CONCURRENCY);
    let st = state.borrow::<Arc<StableState>>().clone();
    let backend = if name == "default" {
        st.blobs.default().ok_or_else(|| {
            JsErrorBox::generic("blob not configured (config blob: section missing)".to_string())
        })?
    } else if let Some(b) = st.blobs.get(&name) {
        b
    } else {
        let tenant = state.borrow::<ReqState>().req.tenant_id.clone();
        st.blob_dynamic
            .get(tenant.as_deref(), &name)
            .ok_or_else(|| JsErrorBox::generic(format!("blob backend '{name}' not configured")))?
    };
    Ok(BatchInput {
        backend,
        items: arr,
        concurrency: conc,
    })
}

/// 一次调用一个审计事件：只记计数，不展开 key（REQ-D §3.2）。
fn audit_batch(state: &OpState, op: &str, count: usize, ok: usize, fail: usize) {
    let st = state.borrow::<Arc<StableState>>();
    super::audit::emit(
        &st.audit,
        "BLOB_BATCH",
        &super::db_session::owner_of(state),
        op,
        &format!("count={count} ok={ok} fail={fail}"),
    );
}

/// 同序结果 → 信封 JSON。`keys` 非 None 时结果行带 key（deleteBatch 契约形状）。
fn finish_batch(
    state: &OpState,
    op: &str,
    keys: Option<&[serde_json::Value]>,
    rs: Result<Vec<Result<(), String>>, String>,
) -> String {
    match rs {
        Err(e) => envelope_err("aborted", e),
        Ok(results) => {
            let ok = results.iter().filter(|r| r.is_ok()).count();
            let fail = results.len() - ok;
            let rows: Vec<serde_json::Value> = results
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    let mut row = match r {
                        Ok(()) => serde_json::json!({"ok": true}),
                        Err(e) => item_error(e),
                    };
                    if let Some(keys) = keys {
                        row["key"] = serde_json::Value::String(
                            keys[i].as_str().unwrap_or_default().to_string(),
                        );
                    }
                    row
                })
                .collect();
            audit_batch(state, op, rows.len(), ok, fail);
            serde_json::json!({"ok": true, "results": rows, "okCount": ok, "failCount": fail})
                .to_string()
        }
    }
}

/// blob.deleteBatch(keys, opts?) → 同序 `[{key, ok, error?}]`；幂等（不存在 = ok:true，
/// 与 del 双驱动语义一致——R5 裁决）。
#[op2]
#[string]
pub async fn op_blob_delete_batch(
    state: Rc<RefCell<OpState>>,
    #[string] keys: String,
    #[string] opts: Option<String>,
) -> Result<String, JsErrorBox> {
    let batch = {
        let mut g = state.borrow_mut();
        parse_batch(&mut g, &keys, opts.as_deref(), "deleteBatch")?
    };
    let (backend, arr, conc) = (batch.backend, batch.items, batch.concurrency);
    let n = arr.len();
    let rs = run_batch(n, conc, |i| {
        let key = arr[i].as_str().unwrap_or_default().to_string();
        let backend = backend.clone();
        async move { backend.del(&key).await.map_err(|e| e.to_string()) }
    })
    .await;
    Ok(finish_batch(
        &state.borrow(),
        "blob.delete_batch",
        Some(&arr),
        rs,
    ))
}

/// blob.copyBatch(pairs, opts?) → 同序 `[{ok, error?}]`（src 保留）。
#[op2]
#[string]
pub async fn op_blob_copy_batch(
    state: Rc<RefCell<OpState>>,
    #[string] pairs: String,
    #[string] opts: Option<String>,
) -> Result<String, JsErrorBox> {
    let batch = {
        let mut g = state.borrow_mut();
        parse_batch(&mut g, &pairs, opts.as_deref(), "copyBatch")?
    };
    let (backend, arr, conc) = (batch.backend, batch.items, batch.concurrency);
    let n = arr.len();
    let rs = run_batch(n, conc, |i| {
        let src = arr[i]["src"].as_str().unwrap_or_default().to_string();
        let dst = arr[i]["dst"].as_str().unwrap_or_default().to_string();
        let backend = backend.clone();
        async move { backend.copy(&src, &dst).await.map_err(|e| e.to_string()) }
    })
    .await;
    Ok(finish_batch(&state.borrow(), "blob.copy_batch", None, rs))
}

/// blob.moveBatch(pairs, opts?) → 同序 `[{ok, error?}]`（src 不再存在；整批中止时
/// error 带已完成前缀长度，调用方按索引续传）。
#[op2]
#[string]
pub async fn op_blob_move_batch(
    state: Rc<RefCell<OpState>>,
    #[string] pairs: String,
    #[string] opts: Option<String>,
) -> Result<String, JsErrorBox> {
    let batch = {
        let mut g = state.borrow_mut();
        parse_batch(&mut g, &pairs, opts.as_deref(), "moveBatch")?
    };
    let (backend, arr, conc) = (batch.backend, batch.items, batch.concurrency);
    let n = arr.len();
    let rs = run_batch(n, conc, |i| {
        let src = arr[i]["src"].as_str().unwrap_or_default().to_string();
        let dst = arr[i]["dst"].as_str().unwrap_or_default().to_string();
        let backend = backend.clone();
        async move { backend.move_to(&src, &dst).await.map_err(|e| e.to_string()) }
    })
    .await;
    Ok(finish_batch(&state.borrow(), "blob.move_batch", None, rs))
}

#[cfg(test)]
#[path = "blob_batch_tests.rs"]
mod tests;
