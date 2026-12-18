//! sidecar ↔ 插件双跑对拍（docs/19 §5）。
//!
//! 两条路径共用引擎 `Engine::handle_line`。泛型通道下差异只应来自 args 形态：
//!   - sidecar 路径：直接把完整 Request JSON 行交给引擎；
//!   - 插件路径：args JSON 对象串 → dispatch_core_with_id（注入 command/version/requestId
//!     后重建同一行）→ 引擎。
//!
//! 断言响应逐字节相等（仅把随机 sessionId 归一化为 `<session>`）。

use std::path::PathBuf;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use oj_xlsx_sheet::{
    MAX_INLINE_ARGS, MAX_INLINE_OPEN_ARGS, OPS, dispatch_core_with_id, error_envelope,
};
use serde_json::{Value, json};
// 适配层新类型：Deref 到 xlsx-sidecar Engine，双跑两侧共用同一实现。
use oj_xlsx_sheet::XlsxEngine as Engine;

fn fixture_xlsx() -> String {
    // 引擎自带的 .xls/.ods 夹具走 convert API 而非 open（口令保护/非 zip 形态），
    // 这里用仓内可正常 open 的最小 xlsx。
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/blank.xlsx")
        .to_string_lossy()
        .into_owned()
}

fn missing_xlsx() -> String {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../xlsx-engine/tests/fixtures/__no_such_workbook__.xlsx")
        .to_string_lossy()
        .into_owned()
}

fn request_line(request_id: &str, fields: &Value) -> String {
    let mut map = fields
        .as_object()
        .expect("fixture must be a JSON object")
        .clone();
    map.insert("version".into(), json!(1u8));
    map.insert("requestId".into(), json!(request_id));
    serde_json::to_string(&Value::Object(map)).expect("fixture is serializable")
}

/// 在两侧各开一个等价 session，返回 (sessionId, 首个 sheetId)。
fn open_session(engine: &mut Engine, request_id: &str, path: &str) -> (String, String) {
    let fields = json!({ "command": "open", "path": path, "locale": "zh" });
    let response = engine
        .handle_line(&request_line(request_id, &fields))
        .expect("open answers inline");
    let value: Value = serde_json::from_str(&response).expect("response is JSON");
    assert_eq!(value["ok"], true, "open failed: {response}");
    (
        value["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_owned(),
        value["result"]["sheets"][0]["id"]
            .as_str()
            .expect("sheetId")
            .to_owned(),
    )
}

/// 泛型通道 args = JSON 对象串（去掉注入字段，sessionId 指向插件侧 session）。
fn plugin_args(op: &str, fields: &Value, session_b: &str) -> String {
    let mut map = fields
        .as_object()
        .expect("fixture must be a JSON object")
        .clone();
    map.remove("command");
    map.remove("version");
    map.remove("requestId");
    if map.contains_key("sessionId") {
        map.insert("sessionId".into(), json!(session_b));
    }
    let _ = op; // op 由 FFI 第一名独立传递，args 内不再携带。
    serde_json::to_string(&Value::Object(map)).expect("serializable")
}

/// 归一化响应里的随机 UUID（每次 open 都生成新 sessionId），其余字节逐字保留。
fn normalized(bytes: impl AsRef<[u8]>) -> String {
    let text = String::from_utf8(bytes.as_ref().to_vec()).expect("responses are UTF-8 JSON");
    let raw = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < raw.len() {
        if is_uuid_at(raw, i) {
            out.push_str("<session>");
            i += 36;
        } else {
            out.push(raw[i] as char);
            i += 1;
        }
    }
    out
}

fn is_uuid_at(bytes: &[u8], offset: usize) -> bool {
    if offset + 36 > bytes.len() {
        return false;
    }
    const HYPHENS: [usize; 4] = [8, 13, 18, 23];
    HYPHENS.iter().all(|&at| bytes[offset + at] == b'-')
        && bytes[offset..offset + 36]
            .iter()
            .enumerate()
            .all(|(at, byte)| HYPHENS.contains(&at) || byte.is_ascii_hexdigit())
}

fn error_code(bytes: &[u8]) -> String {
    let value: Value = serde_json::from_slice(bytes).expect("response is JSON");
    value["error"]["code"]
        .as_str()
        .expect("error envelope has error.code")
        .to_owned()
}

#[test]
fn every_op_byte_matches_sidecar() {
    assert_eq!(
        OPS.len(),
        20,
        "docs/19 §3.2 fully enumerated (+convert_workbook_inline, 2026-12-19)"
    );
    let path = fixture_xlsx();
    let missing = missing_xlsx();

    let mut sidecar = Engine::new();
    let mut plugin = Engine::new();
    let (session_a, sheet_a) = open_session(&mut sidecar, "bootstrap-a", &path);
    let (session_b, _sheet_b) = open_session(&mut plugin, "bootstrap-b", &path);

    let range = json!({
        "startRow": 0, "endRow": 2, "startColumn": 0, "endColumn": 2,
    });

    // close 放在会话类 op 末尾，避免提前释放 session 影响后续读面。
    let fixtures: Vec<(&str, Value)> = vec![
        (
            "open",
            json!({ "command": "open", "path": path, "locale": "zh", "progressive": true }),
        ),
        (
            "read_range",
            json!({
                "command": "read_range", "sessionId": session_a, "sheetId": sheet_a,
                "range": range, "mode": "wait", "foreground": true, "preloadPlan": false,
            }),
        ),
        (
            "read_media",
            json!({ "command": "read_media", "sessionId": session_a, "visualId": "no-such-visual" }),
        ),
        (
            "read_formula_cells",
            json!({
                "command": "read_formula_cells", "sessionId": session_a,
                "sheetId": sheet_a, "background": false,
            }),
        ),
        (
            "find_cells",
            json!({
                "command": "find_cells", "sessionId": session_a, "sheetId": sheet_a,
                "query": "x", "matchCase": false, "matchEntireCell": false,
                "lookIn": "formulas", "wildcards": false, "limit": 5,
            }),
        ),
        (
            "filter_rows",
            json!({
                "command": "filter_rows", "sessionId": session_a, "sheetId": sheet_a,
                "startRow": 0, "endRow": 2, "spans": [], "criteria": [],
            }),
        ),
        (
            "read_row_outline",
            json!({
                "command": "read_row_outline", "sessionId": session_a,
                "sheetId": sheet_a, "background": false,
            }),
        ),
        (
            "close",
            json!({ "command": "close", "sessionId": session_a }),
        ),
        (
            "cancel",
            json!({ "command": "cancel", "targetRequestId": "no-such-request" }),
        ),
        (
            "archive_manifest",
            json!({ "command": "archive_manifest", "path": missing }),
        ),
        (
            "read_entries",
            json!({
                "command": "read_entries", "path": missing, "entries": [],
                "outputDir": "/tmp/oj-xlsx-sheet-diff",
            }),
        ),
        (
            "scan_entries",
            json!({
                "command": "scan_entries", "path": missing, "entries": [], "needle": "x",
            }),
        ),
        (
            "convert_workbook",
            json!({
                "command": "convert_workbook", "path": missing,
                "targetPath": "/tmp/oj-xlsx-sheet-diff/converted.xlsx",
            }),
        ),
        (
            "save_archive",
            json!({
                "command": "save_archive", "sourcePath": missing,
                "targetPath": "/tmp/oj-xlsx-sheet-diff/saved.xlsx",
                "replacements": [], "removals": [], "additions": [], "streamPatches": [],
            }),
        ),
        (
            "recalc_cells",
            json!({
                "command": "recalc_cells", "path": missing,
                "edits": [], "reads": [], "reportStale": false,
            }),
        ),
        (
            "update_external_links",
            json!({ "command": "update_external_links", "path": missing }),
        ),
        (
            "read_external_links",
            json!({ "command": "read_external_links", "path": missing }),
        ),
        (
            "list_external_links",
            json!({ "command": "list_external_links", "path": missing }),
        ),
        (
            "read_external_link_usage",
            json!({ "command": "read_external_link_usage", "path": missing }),
        ),
    ];
    // convert_workbook_inline 豁免字节对拍：该 op 是框架改写 op（暂存→改写为
    // convert_workbook→内联回读），插件路径与 sidecar 直发按设计不同，
    // 专属契约见 tests/convert_inline.rs。
    assert_eq!(
        fixtures.len(),
        OPS.len() - 1,
        "one fixture per op (inline convert exempted)"
    );

    for (op, fields_a) in fixtures {
        let request_id = format!("req-{op}");
        let expected = sidecar
            .handle_line(&request_line(&request_id, &fields_a))
            .unwrap_or_else(|| panic!("sidecar deferred response for {op}"));

        let args = plugin_args(op, &fields_a, &session_b);
        let actual = dispatch_core_with_id(&mut plugin, &request_id, op, &args)
            .unwrap_or_else(|error| panic!("plugin dispatch failed for {op}: {error}"));

        assert_eq!(
            normalized(expected),
            normalized(actual),
            "op {op} drifted between sidecar and plugin",
        );
    }
}

#[test]
fn rejects_oversized_unknown_and_malformed_payloads() {
    let mut engine = Engine::new();
    let request_id = "req-negative";

    // 按 args JSON 字节长计上限：构造恰好 MAX_INLINE_ARGS + 1 的合法对象串。
    let prefix = "{\"path\":\"";
    let suffix = "\"}";
    let fill = "x".repeat(MAX_INLINE_ARGS + 1 - prefix.len() - suffix.len());
    let oversized = format!("{prefix}{fill}{suffix}");
    assert_eq!(oversized.len(), MAX_INLINE_ARGS + 1);
    let response = dispatch_core_with_id(&mut engine, request_id, "open", &oversized).unwrap();
    assert_eq!(
        response,
        error_envelope(
            request_id,
            "payload_too_large",
            format!(
                "inline args {} bytes exceed {} byte cap; for workbooks use inline open \
             (bytes+name, up to {} byte args); blob-key staging (REQ-S2) is not wired yet",
                oversized.len(),
                MAX_INLINE_ARGS,
                MAX_INLINE_OPEN_ARGS,
            )
        )
    );

    let response = dispatch_core_with_id(&mut engine, request_id, "not_an_op", "{}").unwrap();
    assert_eq!(
        response,
        error_envelope(request_id, "unknown_op", "unknown sheet op: not_an_op")
    );

    let response = dispatch_core_with_id(&mut engine, request_id, "open", "bad").unwrap();
    assert_eq!(error_code(&response), "invalid_json");
}

// --- inline 字节自暂存（2026-12-09）--------------------------------------------

/// 当前进程留下的暂存文件集合（按调用方文档名过滤，避免并行测试互相干扰）。
fn staged_files(marker: &str) -> Vec<PathBuf> {
    let prefix = format!("sheet-stage-{}-", std::process::id());
    let mut out: Vec<PathBuf> = Vec::new();
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return out;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        let Some(name) = dir.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name.starts_with(&prefix) {
            continue;
        }
        let Ok(children) = std::fs::read_dir(&dir) else {
            continue;
        };
        for child in children.flatten() {
            let path = child.path();
            if path.file_name().and_then(|name| name.to_str()) == Some(marker) {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn script_session_id(bytes: &[u8]) -> String {
    let value: Value = serde_json::from_slice(bytes).expect("response is JSON");
    assert_eq!(
        value["ok"],
        true,
        "open failed: {}",
        String::from_utf8_lossy(bytes)
    );
    value["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned()
}

#[test]
fn inline_bytes_open_matches_path_open() {
    let path = fixture_xlsx();
    let raw = std::fs::read(&path).expect("fixture is readable");
    let b64 = STANDARD.encode(&raw);

    let mut sidecar = Engine::new();
    let mut plugin = Engine::new();
    let expected = sidecar
        .handle_line(&request_line(
            "req-inline-path",
            &json!({ "command": "open", "path": path, "locale": "zh", "progressive": true }),
        ))
        .expect("sidecar open answers inline");

    let args = json!({
        "bytes": b64, "name": "blank.xlsx", "locale": "zh", "progressive": true,
    })
    .to_string();
    let actual = dispatch_core_with_id(&mut plugin, "req-inline-path", "open", &args)
        .expect("plugin inline open dispatches");

    assert_eq!(
        normalized(expected),
        normalized(&actual),
        "inline open drifted from path open"
    );

    // 临时文件路径不得泄漏进 workbook 模型。
    let value: Value = serde_json::from_slice(&actual).expect("response is JSON");
    assert!(
        !serde_json::to_string(&value["result"])
            .expect("serializable")
            .contains("sheet-stage-"),
        "staging path leaked into workbook model"
    );
}

#[test]
fn close_removes_temp_file() {
    let raw = std::fs::read(fixture_xlsx()).expect("fixture is readable");
    let args = json!({ "bytes": STANDARD.encode(&raw), "name": "stage-close.xlsx" }).to_string();
    let mut engine = Engine::new();

    let response = dispatch_core_with_id(&mut engine, "req-stage-close", "open", &args).unwrap();
    let sid = script_session_id(&response);
    let created = staged_files("stage-close.xlsx");
    assert_eq!(created.len(), 1, "inline open staged exactly one temp file");
    assert_eq!(
        std::fs::read(&created[0]).expect("staged file is readable"),
        raw,
        "staged bytes equal input workbook"
    );

    let close_args = json!({ "sessionId": sid }).to_string();
    let _ = dispatch_core_with_id(&mut engine, "req-stage-close-2", "close", &close_args).unwrap();
    assert!(!created[0].exists(), "close removed the staged temp file");
    assert!(
        !created[0].parent().unwrap().exists(),
        "close removed the staging directory"
    );
}

#[test]
fn inline_open_rejects_bad_base64() {
    let mut engine = Engine::new();
    let args = json!({ "bytes": "!!!not-base64!!!", "name": "bad-b64.xlsx" }).to_string();
    let response = dispatch_core_with_id(&mut engine, "req-bad-b64", "open", &args).unwrap();
    assert_eq!(error_code(&response), "invalid_base64");
    assert!(
        staged_files("bad-b64.xlsx").is_empty(),
        "bad base64 staged no file"
    );
}

#[test]
fn oversized_inline_bytes() {
    let mut engine = Engine::new();
    let prefix = "{\"bytes\":\"";
    let suffix = "\"}";
    let fill = "A".repeat(MAX_INLINE_OPEN_ARGS + 1 - prefix.len() - suffix.len());
    let args = format!("{prefix}{fill}{suffix}");
    assert_eq!(args.len(), MAX_INLINE_OPEN_ARGS + 1);
    let response = dispatch_core_with_id(&mut engine, "req-huge", "open", &args).unwrap();
    assert_eq!(error_code(&response), "payload_too_large");
}
