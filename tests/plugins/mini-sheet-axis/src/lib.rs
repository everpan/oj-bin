//! sheet 轴分发夹具：泛型轴 `generic(sheet)`（docs/19 S1/S2 框架侧验收）。
//! 语义 = 分发管道探针，**不是引擎**：19 op 词表门禁（docs/19 §3.2）+ §3.4 错误信封 +
//! 少量 op 的诚实实现（open/close 会话簿记、find_cells 回声 = 内联保真腿）。
//! 词表外 op → `unknown_op`；词表内未实现 op → `invalid_request`（明示夹具面）。
//! 响应信封逐字按 docs/19 §3.4：`{version, requestId, ok, result?|error?}`（camelCase）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use oj_plugin_ffi::{
    FfiFuture, GenericVtable, HostContext, RResult, RString, catch_future, oj_plugin_entry,
    ready_ok,
};
use serde_json::{Value, json};

/// 内联 args 上限（docs/19 §3.1；generic 通道下即 args JSON 字节长）。
const MAX_INLINE_ARGS: usize = 256 * 1024;

/// 全量 op 词表 = docs/19 §3.2（oj-office 原型 oj-xlsx-sheet 的 OPS 同源）。
const OPS: &[&str] = &[
    "open",
    "read_range",
    "close",
    "read_media",
    "read_formula_cells",
    "find_cells",
    "filter_rows",
    "read_row_outline",
    "cancel",
    "archive_manifest",
    "read_entries",
    "scan_entries",
    "convert_workbook",
    "save_archive",
    "recalc_cells",
    "update_external_links",
    "read_external_links",
    "list_external_links",
    "read_external_link_usage",
];

/// 夹具实现的 op（词表内其余 op → invalid_request 明示夹具面）。
const IMPLEMENTED: &[&str] = &["open", "read_range", "find_cells", "close", "cancel"];

fn sessions() -> &'static Mutex<HashMap<String, ()>> {
    static S: OnceLock<Mutex<HashMap<String, ()>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

fn request_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or_default();
    let seq = REQ_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("mini-sheet-{nanos:x}-{seq:x}")
}
static REQ_SEQ: AtomicU64 = AtomicU64::new(0);

fn error_envelope(request_id: &str, code: &str, message: impl Into<String>) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "version": 1u8,
        "requestId": request_id,
        "ok": false,
        "error": { "code": code, "message": message.into() },
    }))
    .expect("json! is serializable")
}

fn ok_envelope(request_id: &str, result: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "version": 1u8,
        "requestId": request_id,
        "ok": true,
        "result": result,
    }))
    .expect("json! is serializable")
}

/// 纯分发核心（docs/19 §3.4 信封；错误码语义与 oj-xlsx-sheet 原型 dispatch_core 同源）。
fn dispatch(request_id: &str, op: &str, args: &str) -> Vec<u8> {
    if !OPS.contains(&op) {
        return error_envelope(request_id, "unknown_op", format!("unknown sheet op: {op}"));
    }
    if args.len() > MAX_INLINE_ARGS {
        return error_envelope(
            request_id,
            "payload_too_large",
            format!(
                "inline args {} bytes exceed {MAX_INLINE_ARGS} byte cap; stage bytes via blob-key (REQ-S2)",
                args.len()
            ),
        );
    }
    let fields: Value = match serde_json::from_str(args) {
        Ok(v @ Value::Object(_)) => v,
        Ok(_) => {
            return error_envelope(request_id, "invalid_request", "args must be a JSON object");
        }
        Err(e) => {
            return error_envelope(
                request_id,
                "invalid_json",
                format!("Invalid sheet args: {e}"),
            );
        }
    };
    if !IMPLEMENTED.contains(&op) {
        return error_envelope(
            request_id,
            "invalid_request",
            format!(
                "mini-sheet-axis fixture implements only {IMPLEMENTED:?}; '{op}' is word-list valid but not provided"
            ),
        );
    }
    match op {
        "open" => {
            let session = request_id.to_string();
            sessions()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(session.clone(), ());
            ok_envelope(request_id, json!({ "sessionId": session }))
        }
        "read_range" | "close" => {
            let session = fields
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            // read_range 只探在册（幂等）；close 才销毁（REQ-S2 handle 生命周期绑定 close）。
            let held = if op == "read_range" {
                sessions()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains_key(session)
            } else {
                sessions()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(session)
                    .is_some()
            };
            if !held {
                return error_envelope(
                    request_id,
                    "invalid_request",
                    format!("unknown sessionId: '{session}'"),
                );
            }
            if op == "read_range" {
                ok_envelope(
                    request_id,
                    json!({
                        "sheetId": fields.get("sheetId").cloned().unwrap_or(json!(null)),
                        "range": fields.get("range").cloned().unwrap_or(json!(null)),
                        "rows": [],
                    }),
                )
            } else {
                ok_envelope(request_id, json!({}))
            }
        }
        // 内联保真腿：query 逐字回声（64KiB 文本 / base64 字节字段均可断言往返一致）。
        "find_cells" => ok_envelope(
            request_id,
            json!({
                "query": fields.get("query").cloned().unwrap_or(json!(null)),
                "matches": [],
            }),
        ),
        "cancel" => ok_envelope(
            request_id,
            json!({ "cancelled": fields.get("targetRequestId").cloned().unwrap_or(json!(null)) }),
        ),
        _ => error_envelope(request_id, "invalid_request", "unreachable op arm"),
    }
}

extern "C" fn call(op: RString, args: RString) -> FfiFuture {
    // vtable 方法 panic 自行收敛（oj_plugin_entry! 只护 init；catch_future 兜跨界 panic
    // → FFI Err）。dispatch 恒返回信封字节（错误也走信封，FFI Err 仅真异常）。
    catch_future(|| {
        let request_id = request_id();
        let op = op.as_str().to_owned();
        let args = args[..].to_owned();
        ready_ok(dispatch(&request_id, &op, &args))
    })
}

static SHEET_VT: GenericVtable = GenericVtable { call };

fn init(
    _host: oj_plugin_ffi::RArc<HostContext>,
    _cfg: RString,
) -> RResult<oj_plugin_ffi::PluginDescriptor, RString> {
    RResult::Ok(oj_plugin_ffi::PluginDescriptor {
        name: RString::from("mini-sheet-axis"),
        semver: RString::from(env!("CARGO_PKG_VERSION")),
        abi_version: oj_plugin_ffi::ABI_VERSION,
        fingerprint: RString::from(oj_plugin_ffi::HOST_FINGERPRINT),
        desc: RString::from("loader 测试夹具（泛型轴 sheet，docs/19 分发探针）"),
    })
}

oj_plugin_entry!(init, generic(sheet) => &SHEET_VT);
