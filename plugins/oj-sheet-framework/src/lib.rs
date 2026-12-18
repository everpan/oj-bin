//! sheet 泛型轴框架骨架（上游维护）。
//!
//! 边界：本 crate 只持有**框架适配**——`GenericVtable` 装配、`call(op,args)`、
//! OPS 词表门禁、`MAX_INLINE_ARGS`、§3.4 信封、`requestId` 注入、inline 字节
//! 自暂存（base64 → 临时文件 → session 簿记 → close 回收）。
//! 具体引擎（xlsx-engine 等）由下游插件 `register_engine` 注入，本 crate 不依赖
//! 任何引擎源码，也不声明 `oj_plugin_entry!`（那是具体插件的事）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as Base64Engine;
use base64::engine::general_purpose::STANDARD;
use oj_plugin_ffi::{
    ABI_VERSION, FfiFuture, GenericVtable, HOST_FINGERPRINT, PluginDescriptor, RString,
    catch_future, ready_err,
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
    // 内联字节转换（oj-office 网盘 .xls/.ods 只读预览，2026-12-19）：框架暂存后
    // 改写为引擎认的 convert_workbook 命令，sidecar 零改；产物内联回读 xlsx_b64。
    "convert_workbook_inline",
];

static AXIS: OnceLock<Mutex<Box<dyn SheetEngine>>> = OnceLock::new();
static REQ_SEQ: AtomicU64 = AtomicU64::new(0);

/// 具体插件在 `init` 里注入引擎实例；重复注入忽略第一次（OnceLock 语义）。
pub fn register_engine<E: SheetEngine + 'static>(engine: E) {
    let _ = AXIS.set(Mutex::new(Box::new(engine)));
}

/// 框架侧插件描述骨架（下游 `init` 传入**自己的** name/semver 原样返回）。
/// abi/fingerprint 由框架钉死与宿主一致；semver 若钉成本 crate 版本，宿主
/// `plugins:` 的 semver pin（`oj-xlsx-sheet@0.1.x`）将永远匹配不上。
pub fn descriptor(name: &str, semver: &str) -> PluginDescriptor {
    PluginDescriptor {
        name: RString::from(name),
        semver: RString::from(semver),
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

/// 清洗调用方给的文档名：只留 basename，剥路径分隔符与控制字符（**保留非 ASCII**——
/// 中文等工作簿名是常态，ASCII 白名单会把 "预算表.xlsx" 剁成 "xlsx"）；尾点/尾空格
/// 去除（Windows 兼容），空则回落缺省名。杜绝 `..`/路径穿越（basename 已断目录）。
/// 引擎的 `open` 用文件名（含扩展）作响应 `name`，所以内联腿必须把它带过来。
fn safe_doc_name(raw: Option<&str>) -> String {
    let base = raw
        .and_then(|name| Path::new(name).file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("workbook.xlsx");
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\'))
        .collect();
    let cleaned = cleaned.trim_matches(|c| c == '.' || c == ' ');
    if cleaned.is_empty() {
        "workbook.xlsx".into()
    } else {
        cleaned.into()
    }
}

/// 暂存孤儿判定 TTL：超过即视为被遗弃（handler 超时 / panic / 从不 close）。
const STAGE_TTL: std::time::Duration = std::time::Duration::from_secs(3600);

/// 孤儿暂存清扫（own-pid only）：被遗弃的 session 会把 staged 目录永久留在
/// TMPDIR。每次 inline open 前清扫本进程 `sheet-stage-<pid>-*` 中**未登记**且
/// 超过 TTL 的目录（STAGED 在册 = 活会话，跳过）。只扫 own-pid：其他进程的
/// staged 目录归其进程管——跨进程删活会话文件会打断正在进行的读面。
fn sweep_orphan_stage(ttl: std::time::Duration) {
    let now = std::time::SystemTime::now();
    let held: Vec<PathBuf> = staged()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .values()
        .cloned()
        .collect();
    let prefix = format!("sheet-stage-{}-", std::process::id());
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with(&prefix) {
            continue;
        }
        let dir = entry.path();
        if held.iter().any(|p| p.parent() == Some(&dir)) {
            continue;
        }
        let age_ok = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .map(|age| age > ttl)
            .unwrap_or(false);
        if age_ok {
            let _ = std::fs::remove_dir_all(&dir);
        }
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
    sweep_orphan_stage(STAGE_TTL);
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

/// close 后回收该 session 的临时文件（best-effort：删不掉也不影响语义）。
fn unstage_close(session_id: Option<&str>) {
    let Some(sid) = session_id else {
        return;
    };
    let path = staged()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(sid);
    if let Some(path) = path {
        remove_staged_file(&path);
    }
}

fn remove_staged_file(path: &Path) {
    let _ = std::fs::remove_file(path);
    if let Some(dir) = path.parent() {
        let _ = std::fs::remove_dir(dir);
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
        _ => remove_staged_file(&path),
    }
}

/// inline convert 的回包内联：引擎成功后读 targetPath 产物 base64 进
/// `result.xlsx_b64`；失败信封原样返回（清理由调用方完成）。
fn inject_inline_convert(request_id: &str, input: &Path, mut response: Vec<u8>) -> Vec<u8> {
    let value: Value = match serde_json::from_slice(&response) {
        Ok(value) => value,
        Err(_) => return response,
    };
    if value["ok"] != true {
        return response;
    }
    let target = input.with_extension("xlsx");
    let bytes = match std::fs::read(&target) {
        Ok(bytes) if !bytes.is_empty() => bytes,
        Ok(_) => {
            return error_envelope(request_id, "convert_failed", "converted workbook is empty");
        }
        Err(error) => {
            return error_envelope(
                request_id,
                "convert_failed",
                format!("read converted workbook: {error}"),
            );
        }
    };
    let mut value = value;
    if let Some(result) = value.get_mut("result").and_then(Value::as_object_mut) {
        result.insert("xlsx_b64".into(), Value::String(STANDARD.encode(bytes)));
    }
    match serde_json::to_vec(&value) {
        Ok(v) => {
            response = v;
            response
        }
        Err(_) => response,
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
            too_large_message(args.len(), MAX_INLINE_OPEN_ARGS),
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
    // 仅 inline open / inline convert 放宽到 64MiB；其余 op 仍是 docs/19 §3.1 的 256KiB。
    let cap = if (op == "open" || op == "convert_workbook_inline") && fields.contains_key("bytes") {
        MAX_INLINE_OPEN_ARGS
    } else {
        MAX_INLINE_ARGS
    };
    if args.len() > cap {
        return Ok(error_envelope(
            request_id,
            "payload_too_large",
            too_large_message(args.len(), cap),
        ));
    }

    // open / inline convert 的腿：base64 → 临时文件，args 改写成引擎认的 path。
    // inline convert 另派框架自有 targetPath（转换产物），回包内联后随输入同清理。
    let inline_convert = op == "convert_workbook_inline";
    let staged_path = if op == "open" || inline_convert {
        match stage_inline_open(request_id, &mut fields) {
            Ok(path) => path,
            Err(envelope) => return Ok(envelope),
        }
    } else {
        None
    };
    if inline_convert && let Some(input) = staged_path.as_ref() {
        let target = input.with_extension("xlsx");
        fields.insert("targetPath".into(), json!(target.to_string_lossy()));
    }

    // op 来自 FFI 参数，是唯一权威；args 中携带的 command/version/requestId 一律覆盖。
    // close 的 sessionId 提前取出（fields 随 line 序列化被消费；回收在引擎 close 之后）。
    let close_sid = if op == "close" {
        fields
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned)
    } else {
        None
    };
    // inline convert 落成引擎认的原生命令（sidecar 零改）；其余 op 原词透传。
    fields.insert(
        "command".into(),
        json!(if inline_convert {
            "convert_workbook"
        } else {
            op
        }),
    );
    fields.insert("version".into(), json!(1u8));
    fields.insert("requestId".into(), json!(request_id));
    let line = serde_json::to_string(&Value::Object(fields))
        .map_err(|error| format!("serialize request: {error}"))?;

    let response = match engine.handle_line(&line) {
        Some(response) => response.into_bytes(),
        None => {
            if let Some(path) = staged_path {
                remove_staged_file(&path);
            }
            return Ok(error_envelope(
                request_id,
                "engine_deferred",
                "engine deferred this op off-loop (multi-thread recalc writes its response to \
                 stdout, which the axis cannot deliver); build xlsx-engine with the \
                 `single-thread` feature for inline recalc, or await the S3 async legs",
            ));
        }
    };
    if inline_convert && let Some(input) = staged_path.as_ref() {
        let response = inject_inline_convert(request_id, input, response);
        if let Some(path) = staged_path {
            remove_staged_file(&path);
        }
        return Ok(response);
    }
    if let Some(path) = staged_path {
        record_staged_path(path, &response);
    }
    // close 的暂存回收放在引擎 close **之后**：Windows 上引擎仍持有 staged 文件句柄时
    // 删除必失败（句柄随引擎 close 释放）。
    if op == "close" {
        unstage_close(close_sid.as_deref());
    }
    Ok(response)
}

/// payload_too_large 文案：blob-key 暂存通道（REQ-S2）框架侧尚未接线，文案必须指向
/// 真实可行的替代（inline open 64MiB），否则超限调用方拿到的是死胡同。
fn too_large_message(len: usize, cap: usize) -> String {
    format!(
        "inline args {len} bytes exceed {cap} byte cap; for workbooks use inline open \
         (bytes+name, up to {MAX_INLINE_OPEN_ARGS} byte args); blob-key staging (REQ-S2) \
         is not wired yet"
    )
}

/// 自动生成 requestId 的分发核心。
pub fn dispatch_core<E: SheetEngine + ?Sized>(
    engine: &mut E,
    op: &str,
    args: &str,
) -> Result<Vec<u8>, String> {
    dispatch_core_with_id(engine, &request_id(), op, args)
}

/// 框架自有 tokio 运行时：引擎分发卸载到这里（大工作簿解析数秒级，同步跑在
/// `call` 里会钉死宿主 bridge 线程且看门狗不可取消——与 oj-bus-kafka/oj-blob-s3
/// 同一 `spawn_ffi_future` 先例）。
fn axis_rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("sheet axis runtime build")
    })
}

extern "C" fn call(op: RString, args: RString) -> FfiFuture {
    catch_future(|| {
        let op = op.as_str().to_owned();
        let args = args[..].to_owned();
        let axis = match AXIS.get() {
            Some(axis) => axis,
            None => return ready_err("sheet engine not registered (missing register_engine)"),
        };
        // 引擎 panic 发生在持锁期间 → Mutex 恒 poisoned；into_inner 收敛为继续服务
        //（catch_future 已把 panic 折成 FFI Err，锁数据仍是有效的 Box<dyn SheetEngine>）。
        oj_plugin_ffi::spawn_ffi_future(axis_rt(), async move {
            let mut axis = axis.lock().unwrap_or_else(|error| error.into_inner());
            match dispatch_core(axis.as_mut(), &op, &args) {
                Ok(bytes) => Ok(bytes),
                Err(message) => Err(message),
            }
        })
    })
}

/// 供具体插件放进 `static VT` 的泛型轴 vtable（const，无引擎类型参数）。
pub const fn sheet_vtable() -> GenericVtable {
    GenericVtable { call }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 全 crate 测试串行：TTL=0 的 sweep 腿会扫进程级 TMPDIR，与并行 staging 腿
    /// 在「create_dir → 登记」窗口竞态（sweep 可删掉 in-flight 未登记目录）。
    static GATE: Mutex<()> = Mutex::new(());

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
        assert_eq!(OPS.len(), 20); // convert_workbook_inline 入列（2026-12-19）后 19→20
        let mut engine = StubEngine;
        assert_eq!(
            code(&dispatch_core_with_id(&mut engine, "rid", "not_an_op", "{}").unwrap()),
            "unknown_op"
        );
        assert_eq!(
            code(&dispatch_core_with_id(&mut engine, "rid", "open", "bad").unwrap()),
            "invalid_json"
        );
        assert_eq!(
            code(&dispatch_core_with_id(&mut engine, "rid", "open", "[]").unwrap()),
            "invalid_request"
        );
        let huge = format!("{{\"path\":\"{}\"}}", "x".repeat(MAX_INLINE_ARGS));
        assert_eq!(
            code(&dispatch_core_with_id(&mut engine, "rid", "open", &huge).unwrap()),
            "payload_too_large"
        );
    }

    #[test]
    fn inline_open_stages_and_close_cleans() {
        let _g = GATE.lock().unwrap();

        let mut engine = StubEngine;
        let b64 = STANDARD.encode(b"stub-workbook-bytes");
        let args = json!({ "bytes": b64, "name": "../evil.xlsx" }).to_string();
        let response = dispatch_core_with_id(&mut engine, "rid", "open", &args).unwrap();
        let value: Value = serde_json::from_slice(&response).expect("response is JSON");
        assert_eq!(value["ok"], true);
        assert_eq!(value["result"]["size"], 19);
        assert_eq!(
            value["result"]["name"], "evil.xlsx",
            "path traversal cleaned"
        );
        let path = staged()
            .lock()
            .unwrap()
            .get("stub-session")
            .cloned()
            .expect("staged path");
        assert!(path.exists());
        assert_eq!(std::fs::read(&path).unwrap(), b"stub-workbook-bytes");

        let _ = dispatch_core_with_id(
            &mut engine,
            "rid2",
            "close",
            r#"{"sessionId":"stub-session"}"#,
        )
        .unwrap();
        assert!(!path.exists(), "close removed staged file");
        assert!(
            !path.parent().unwrap().exists(),
            "close removed staging dir"
        );
    }

    #[test]
    fn bad_base64_stages_nothing() {
        let mut engine = StubEngine;
        let args = json!({ "bytes": "!!!", "name": "bad.xlsx" }).to_string();
        assert_eq!(
            code(&dispatch_core_with_id(&mut engine, "rid", "open", &args).unwrap()),
            "invalid_base64"
        );
    }

    /// 非 ASCII 文档名保留（ASCII 白名单曾把 "预算表.xlsx" 剁成 "xlsx"）。
    #[test]
    fn non_ascii_doc_name_is_preserved() {
        let _g = GATE.lock().unwrap();

        let mut engine = StubEngine;
        let b64 = STANDARD.encode(b"stub-bytes");
        let args = json!({ "bytes": b64, "name": "预算表.xlsx" }).to_string();
        let value: Value = serde_json::from_slice(
            &dispatch_core_with_id(&mut engine, "rid", "open", &args).unwrap(),
        )
        .unwrap();
        assert_eq!(value["result"]["name"], "预算表.xlsx");
        let _ = dispatch_core_with_id(
            &mut engine,
            "rid-close",
            "close",
            r#"{"sessionId":"stub-session"}"#,
        )
        .unwrap();
    }

    /// 引擎 off-loop（多线程 recalc 腿）→ 结构化 engine_deferred 信封，响应不再
    /// 丢失到宿主 stdout 也不是无 code 的 FFI Err。
    #[test]
    fn deferred_engine_leg_returns_structured_envelope() {
        struct DeferringEngine;
        impl SheetEngine for DeferringEngine {
            fn handle_line(&mut self, _line: &str) -> Option<String> {
                None
            }
        }
        let mut engine = DeferringEngine;
        assert_eq!(
            code(&dispatch_core_with_id(&mut engine, "rid", "recalc_cells", "{}").unwrap()),
            "engine_deferred"
        );
    }

    /// 评审回归：inline open 遇引擎 off-loop（engine_deferred）时立即回收暂存文件，
    /// 不留未登记孤儿目录等 1h 清扫。
    #[test]
    fn deferred_inline_open_cleans_staged_file() {
        let _g = GATE.lock().unwrap();

        struct DeferringEngine;
        impl SheetEngine for DeferringEngine {
            fn handle_line(&mut self, _line: &str) -> Option<String> {
                None
            }
        }
        let mut engine = DeferringEngine;
        let before = staged_dir_count();
        let before_tracked = staged().lock().unwrap().len();
        let args =
            json!({ "bytes": STANDARD.encode(b"deferred-bytes"), "name": "d.xlsx" }).to_string();
        let resp = dispatch_core_with_id(&mut engine, "rid-def", "open", &args).unwrap();
        assert_eq!(code(&resp), "engine_deferred");
        assert_eq!(staged_dir_count(), before, "deferred 分支须清掉暂存目录");
        assert_eq!(
            staged().lock().unwrap().len(),
            before_tracked,
            "deferred 分支不得新增登记"
        );
    }

    fn staged_dir_count() -> usize {
        let prefix = format!("sheet-stage-{}-", std::process::id());
        std::fs::read_dir(std::env::temp_dir())
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
                    .count()
            })
            .unwrap_or(0)
    }

    /// 孤儿清扫：未登记超龄目录回收、在册活会话跳过。TTL=0 的 sweep 侧用有界轮询
    /// 等 mtime 粒度（不许固定 sleep 当同步——样板见 deadline 纪律）。
    #[test]
    fn orphan_stage_sweep_skips_registered() {
        let _g = GATE.lock().unwrap();

        let pid = std::process::id();
        let live = std::env::temp_dir().join(format!("sheet-stage-{pid}-swl"));
        let orphan = std::env::temp_dir().join(format!("sheet-stage-{pid}-swo"));
        let _ = std::fs::remove_dir_all(&live);
        let _ = std::fs::remove_dir_all(&orphan);
        std::fs::create_dir_all(&live).unwrap();
        std::fs::create_dir_all(&orphan).unwrap();
        let live_file = live.join("wb.xlsx");
        std::fs::write(&live_file, b"x").unwrap();
        staged()
            .lock()
            .unwrap()
            .insert("swl-sweep".into(), live_file.clone());
        sweep_orphan_stage(std::time::Duration::ZERO);
        assert!(live_file.exists(), "registered session survives sweep");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while orphan.exists() && std::time::Instant::now() < deadline {
            sweep_orphan_stage(std::time::Duration::ZERO);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!orphan.exists(), "orphan swept at TTL 0");
        let _ = std::fs::remove_dir_all(&live);
        staged().lock().unwrap().remove("swl-sweep");
    }
}
