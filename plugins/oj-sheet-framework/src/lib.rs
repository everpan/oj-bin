//! sheet 泛型轴框架骨架（上游维护）。
//!
//! 边界：本 crate 只持有**框架适配**——`GenericVtable` 装配、`call(op,args)`、
//! OPS 词表门禁、`MAX_INLINE_ARGS`、§3.4 信封、`requestId` 注入、inline 字节
//! 自暂存（base64 → 临时文件 → session 簿记 → close 回收）。
//! 具体引擎（xlsx-engine 等）由下游插件 `register_engine` 注入，本 crate 不依赖
//! 任何引擎源码，也不声明 `oj_plugin_entry!`（那是具体插件的事）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as Base64Engine;
use base64::engine::general_purpose::STANDARD;
use oj_plugin_ffi::{
    ABI_VERSION, FfiFuture, HOST_FINGERPRINT, GenericVtable, PluginDescriptor, RString, catch_future,
    ready_err, ready_ok,
};
use serde_json::{Map, Value, json};

/// 具体引擎注入点。`handle_line` 收完整请求 JSON 行，返回 §3.4 响应串；
/// `None` = 异步腿（引擎把响应交出去），视为框架无法内联回包。
pub trait SheetEngine: Send {
    fn handle_line(&mut self, line: &str) -> Option<String>;
}

/// 内联 JSON args 上限（docs/19 §3.1；泛型通道下按 args JSON 字节长计）。
pub const MAX_INLINE_ARGS: usize = 256 * 1024;
/// `open` 内联腿专属上限：base64 整包字节远超 256KiB，单独放宽；其余 op 仍走
/// `MAX_INLINE_ARGS`。64MiB args 约装 48MiB 原始工作簿。
pub const MAX_INLINE_OPEN_ARGS: usize = 64 * 1024 * 1024;

/// 全量 op 词表 = 引擎 `Command` 的 snake_case tag（docs/19 §3.2）。
pub const OPS: &[&str] = &[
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

static AXIS: OnceLock<Mutex<Box<dyn SheetEngine>>> = OnceLock::new();
static REQ_SEQ: AtomicU64 = AtomicU64::new(0);

/// 具体插件在 `init` 里注入引擎实例；重复注入忽略第一次（OnceLock 语义）。
pub fn register_engine<E: SheetEngine + 'static>(engine: E) {
    let _ = AXIS.set(Mutex::new(Box::new(engine)));
}

/// 框架侧插件描述（下游 `init` 原样返回，保证 abi/fingerprint 与宿主一致）。
pub fn descriptor() -> PluginDescriptor {
    PluginDescriptor {
        name: RString::from("oj-xlsx-sheet"),
        semver: RString::from(env!("CARGO_PKG_VERSION")),
        abi_version: ABI_VERSION,
        fingerprint: RString::from(HOST_FINGERPRINT),
        desc: RString::from("xlsx-engine generic sheet axis with inline open staging"),
    }
}

/// inline open 自暂存：`sessionId → 临时文件路径`。引擎 close 不删文件（那是
/// 旧 sidecar /sheet/unstage 的职责），框架接管这份映射，close 时 best-effort 删除。
static STAGED: OnceLock<Mutex<HashMap<String, PathBuf>>> = OnceLock::new();
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn staged() -> &'static Mutex<HashMap<String, PathBuf>> {
    STAGED.get_or_init(|| Mutex::new(HashMap::new()))
}

fn request_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or_default();
    let seq = REQ_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("sheet-{nanos:x}-{seq:x}")
}

/// 结构化错误信封，形状逐字复用引擎（docs/19 §3.4）。
pub fn error_envelope(request_id: &str, code: &'static str, message: impl Into<String>) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "version": 1u8,
        "requestId": request_id,
        "ok": false,
        "error": { "code": code, "message": message.into() },
    }))
    .expect("json! is serializable")
}

/// 清洗调用方给的文档名：只留 basename 与安全字符，杜绝 `..`/路径穿越。
/// 引擎的 `open` 用文件名（含扩展）作响应 `name`，所以内联腿必须把它带过来。
fn safe_doc_name(raw: Option<&str>) -> String {
    let base = raw
        .and_then(|name| Path::new(name).file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("workbook.xlsx");
    let cleaned: String = base
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ' '))
        .collect();
    let cleaned = cleaned.trim_matches(|c| c == '.' || c == ' ');
    if cleaned.is_empty() {
        "workbook.xlsx".into()
    } else {
        cleaned.into()
    }
}

/// 把 `open.bytes`（base64 字符串）解码落盘，改写 args 为引擎能认的 `path`。
/// 每个 session 独占一个 `sheet-stage-<pid>-<seq>/` 目录，文件名取调用方 `name`
/// （清洗后），这样引擎响应里的 `name` 与 path 腿逐字一致，close 也能整目录回收。
/// `Ok(None)` = args 无内联字节（原 path 腿，零开销透传）；`Err(envelope)` = 业务错。
fn stage_inline_open(
    request_id: &str,
    fields: &mut Map<String, Value>,
) -> Result<Option<PathBuf>, Vec<u8>> {
    let Some(raw) = fields.remove("bytes") else {
        return Ok(None);
    };
    let name = safe_doc_name(fields.remove("name").as_ref().and_then(Value::as_str));
    let Some(b64) = raw.as_str() else {
        return Err(error_envelope(
            request_id,
            "invalid_base64",
            "open.bytes must be a base64 string",
        ));
    };
    let bytes = match STANDARD.decode(b64) {
        Ok(bytes) => bytes,
        Err(error) => {
            return Err(error_envelope(
                request_id,
                "invalid_base64",
                format!("open.bytes is not valid base64: {error}"),
            ));
        }
    };
    if bytes.is_empty() {
        return Err(error_envelope(
            request_id,
            "invalid_base64",
            "open.bytes decodes to an empty workbook",
        ));
    }
    let dir = std::env::temp_dir().join(format!(
        "sheet-stage-{}-{}",
        std::process::id(),
        TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    if let Err(error) = std::fs::create_dir(&dir) {
        return Err(error_envelope(
            request_id,
            "stage_failed",
            format!("cannot create staging dir: {error}"),
        ));
    }
    let path = dir.join(name);
    if let Err(error) = std::fs::write(&path, &bytes) {
        let _ = std::fs::remove_dir(&dir);
        return Err(error_envelope(
            request_id,
            "stage_failed",
            format!("cannot stage inline workbook: {error}"),
        ));
    }
    fields.insert("path".into(), json!(path.to_string_lossy()));
    Ok(Some(path))
}

/// `close` 前回收该 session 的临时文件（best-effort：删不掉也不影响引擎 close）。
fn unstage_close(fields: &Map<String, Value>) {
    let Some(sid) = fields.get("sessionId").and_then(Value::as_str) else {
        return;
    };
    let path = staged()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(sid);
    if let Some(path) = path {
        let _ = std::fs::remove_file(&path);
        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

/// open 成功后登记 sessionId → 临时文件；失败则立即清掉（无人认领）。
fn record_staged_path(path: PathBuf, response: &[u8]) {
    let value: Value = serde_json::from_slice(response).unwrap_or(Value::Null);
    let ok = value["ok"] == true;
    let session_id = value["result"]["sessionId"].as_str().map(str::to_owned);
    match (ok, session_id) {
        (true, Some(sid)) => {
            staged()
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .insert(sid, path);
        }
        _ => {
            let _ = std::fs::remove_file(&path);
            if let Some(dir) = path.parent() {
                let _ = std::fs::remove_dir(dir);
            }
        }
    }
}

/// 可注入 requestId 的纯分发核心，供双跑对拍使用。
///
/// 泛型通道下 args 已是 JSON 对象串（无帧头）；门禁、注入与信封与 sidecar 路径一致。
pub fn dispatch_core_with_id<E: SheetEngine + ?Sized>(
    engine: &mut E,
    request_id: &str,
    op: &str,
    args: &str,
) -> Result<Vec<u8>, String> {
    // 解析前先上全局硬顶：无论什么 op，超过 inline open 上限一律拒（避免巨大 JSON
    // 进 parser）。op 专属上限在解析后按是否有内联 bytes 再收一道。
    if args.len() > MAX_INLINE_OPEN_ARGS {
        return Ok(error_envelope(
            request_id,
            "payload_too_large",
            format!(
                "inline args {} bytes exceed {} byte cap; stage bytes via blob-key (REQ-S2)",
                args.len(),
                MAX_INLINE_OPEN_ARGS
            ),
        ));
    }
    if !OPS.contains(&op) {
        return Ok(error_envelope(
            request_id,
            "unknown_op",
            format!("unknown sheet op: {op}"),
        ));
    }

    let mut fields = match serde_json::from_str::<Value>(args) {
        Ok(Value::Object(map)) => map,
        Ok(_) => {
            return Ok(error_envelope(
                request_id,
                "invalid_request",
                "args must be a JSON object",
            ));
        }
        Err(error) => {
            return Ok(error_envelope(
                request_id,
                "invalid_json",
                format!("Invalid sheet args: {error}"),
            ));
        }
    };
    // 仅 inline open 放宽到 64MiB；其余 op 仍是 docs/19 §3.1 的 256KiB。
    let cap = if op == "open" && fields.contains_key("bytes") {
        MAX_INLINE_OPEN_ARGS
    } else {
        MAX_INLINE_ARGS
    };
    if args.len() > cap {
        return Ok(error_envelope(
            request_id,
            "payload_too_large",
            format!(
                "inline args {} bytes exceed {} byte cap; stage bytes via blob-key (REQ-S2)",
                args.len(),
                cap
            ),
        ));
    }

    // close 先回收临时文件（在引擎 close 之前，sessionId 取自 args）。
    if op == "close" {
        unstage_close(&fields);
    }
    // open 的 inline 腿：base64 → 临时文件，args 改写成引擎认的 path。
    let staged_path = if op == "open" {
        match stage_inline_open(request_id, &mut fields) {
            Ok(path) => path,
            Err(envelope) => return Ok(envelope),
        }
    } else {
        None
    };

    // op 来自 FFI 参数，是唯一权威；args 中携带的 command/version/requestId 一律覆盖。
    fields.insert("command".into(), json!(op));
    fields.insert("version".into(), json!(1u8));
    fields.insert("requestId".into(), json!(request_id));
    let line = serde_json::to_string(&Value::Object(fields))
        .map_err(|error| format!("serialize request: {error}"))?;

    let response = match engine.handle_line(&line) {
        Some(response) => response.into_bytes(),
        None => return Err("engine deferred response to stdout (recalc off-loop)".into()),
    };
    if let Some(path) = staged_path {
        record_staged_path(path, &response);
    }
    Ok(response)
}

/// 自动生成 requestId 的分发核心。
pub fn dispatch_core<E: SheetEngine + ?Sized>(engine: &mut E, op: &str, args: &str) -> Result<Vec<u8>, String> {
    dispatch_core_with_id(engine, &request_id(), op, args)
}

extern "C" fn call(op: RString, args: RString) -> FfiFuture {
    catch_future(|| {
        let op = op.as_str().to_owned();
        let args = args[..].to_owned();
        let axis = match AXIS.get() {
            Some(axis) => axis,
            None => return ready_err("sheet engine not registered (missing register_engine)"),
        };
        let mut axis = match axis.lock() {
            Ok(guard) => guard,
            Err(error) => return ready_err(format!("sheet axis lock poisoned: {error}")),
        };
        match dispatch_core(axis.as_mut(), &op, &args) {
            Ok(bytes) => ready_ok(bytes),
            Err(message) => ready_err(message),
        }
    })
}

/// 供具体插件放进 `static VT` 的泛型轴 vtable（const，无引擎类型参数）。
pub const fn sheet_vtable() -> GenericVtable {
    GenericVtable { call }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 最小引擎桩：把 path 腿落盘的文件大小回显在 result 里，验证框架改写 args 正确。
    struct StubEngine;
    impl SheetEngine for StubEngine {
        fn handle_line(&mut self, line: &str) -> Option<String> {
            let request: Value = serde_json::from_str(line).expect("framework emits JSON");
            let path = request["path"].as_str().unwrap_or("");
            let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            Some(json!({
                "version": 1u8,
                "requestId": request["requestId"],
                "ok": true,
                "result": { "sessionId": "stub-session", "size": size, "name": Path::new(path).file_name().and_then(|n| n.to_str()) },
            }).to_string())
        }
    }

    fn code(bytes: &[u8]) -> String {
        let value: Value = serde_json::from_slice(bytes).expect("response is JSON");
        value["error"]["code"].as_str().unwrap_or("").to_owned()
    }

    #[test]
    fn vocabulary_and_envelope_gate() {
        assert_eq!(OPS.len(), 19);
        let mut engine = StubEngine;
        assert_eq!(code(&dispatch_core_with_id(&mut engine, "rid", "not_an_op", "{}").unwrap()), "unknown_op");
        assert_eq!(code(&dispatch_core_with_id(&mut engine, "rid", "open", "bad").unwrap()), "invalid_json");
        assert_eq!(code(&dispatch_core_with_id(&mut engine, "rid", "open", "[]").unwrap()), "invalid_request");
        let huge = format!("{{\"path\":\"{}\"}}", "x".repeat(MAX_INLINE_ARGS));
        assert_eq!(code(&dispatch_core_with_id(&mut engine, "rid", "open", &huge).unwrap()), "payload_too_large");
    }

    #[test]
    fn inline_open_stages_and_close_cleans() {
        let mut engine = StubEngine;
        let b64 = STANDARD.encode(b"stub-workbook-bytes");
        let args = json!({ "bytes": b64, "name": "../evil.xlsx" }).to_string();
        let response = dispatch_core_with_id(&mut engine, "rid", "open", &args).unwrap();
        let value: Value = serde_json::from_slice(&response).expect("response is JSON");
        assert_eq!(value["ok"], true);
        assert_eq!(value["result"]["size"], 19);
        assert_eq!(value["result"]["name"], "evil.xlsx", "path traversal cleaned");
        let path = staged().lock().unwrap().get("stub-session").cloned().expect("staged path");
        assert!(path.exists());
        assert_eq!(std::fs::read(&path).unwrap(), b"stub-workbook-bytes");

        let _ = dispatch_core_with_id(&mut engine, "rid2", "close", r#"{"sessionId":"stub-session"}"#).unwrap();
        assert!(!path.exists(), "close removed staged file");
        assert!(!path.parent().unwrap().exists(), "close removed staging dir");
    }

    #[test]
    fn bad_base64_stages_nothing() {
        let mut engine = StubEngine;
        let args = json!({ "bytes": "!!!", "name": "bad.xlsx" }).to_string();
        assert_eq!(code(&dispatch_core_with_id(&mut engine, "rid", "open", &args).unwrap()), "invalid_base64");
    }
}
