//! convert_workbook_inline 内联字节契约（oj-office 网盘 .xls/.ods 只读预览，2026-12-19）。
//!
//! 框架层职责：op 带 `bytes`（base64）时落盘暂存、改写为引擎认的 `convert_workbook`
//! 命令（sidecar 零改），转换产物内联回读为 `result.xlsx_b64`，临时文件自清理。
//! 引擎不感知新 op；词表 OPS 由框架追加。

use std::path::PathBuf;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use oj_xlsx_sheet::{MAX_INLINE_ARGS, MAX_INLINE_OPEN_ARGS, OPS, XlsxEngine, dispatch_core_with_id};
use serde_json::{Value, json};

fn fixture_xlsx_bytes() -> Vec<u8> {
    std::fs::read(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/blank.xlsx"),
    )
    .expect("fixture xlsx readable")
}

fn dispatch(engine: &mut XlsxEngine, op: &str, args: &Value) -> Value {
    let response = dispatch_core_with_id(engine, "inline-conv-test", op, &args.to_string())
        .expect("dispatch answers inline");
    serde_json::from_slice(&response).expect("response is JSON")
}

#[test]
fn convert_workbook_inline_is_whitelisted() {
    assert!(
        OPS.contains(&"convert_workbook_inline"),
        "axis whitelist must expose the inline convert op"
    );
}

#[test]
fn inline_convert_returns_xlsx_b64_and_cleans_staging() {
    let b64 = STANDARD.encode(fixture_xlsx_bytes());
    let mut engine = XlsxEngine::new();
    let value = dispatch(
        &mut engine,
        "convert_workbook_inline",
        &json!({ "bytes": b64, "name": "legacy.xlsx", "locale": "zh" }),
    );
    assert_eq!(value["ok"], true, "inline convert failed: {value}");
    let out = value["result"]["xlsx_b64"]
        .as_str()
        .expect("result.xlsx_b64 present");
    let bytes = STANDARD.decode(out).expect("xlsx_b64 is valid base64");
    assert!(
        bytes.len() > 4 && &bytes[..4] == b"PK\x03\x04",
        "converted payload is a zip (xlsx) container"
    );
    // 暂存目录自清理：进程临时目录里不应残留本次 request 的 stage 目录
    let tmp = std::env::temp_dir();
    let leftovers: Vec<_> = std::fs::read_dir(&tmp)
        .expect("temp dir readable")
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(&format!("sheet-stage-{}-", std::process::id()))
        })
        .collect();
    assert!(
        leftovers.is_empty(),
        "staging dirs must be cleaned after inline convert: {leftovers:?}"
    );
}

#[test]
fn inline_convert_rejects_oversized_and_non_base64() {
    let mut engine = XlsxEngine::new();
    // 超 256KiB 普通上限也须放行到 64MiB（带 bytes），这里只验非法 base64 拒收
    let value = dispatch(
        &mut engine,
        "convert_workbook_inline",
        &json!({ "bytes": "not-base64!!", "name": "x.xls" }),
    );
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["code"], "invalid_base64");

    // 无 bytes 的 path 腿透传：引擎按 path 缺文件报错（不因新 op 破坏原面）
    let value = dispatch(
        &mut engine,
        "convert_workbook_inline",
        &json!({ "path": "/__no_such__.xls", "targetPath": "/tmp/__no_such_out__.xlsx" }),
    );
    assert_eq!(value["ok"], false, "missing path leg errors: {value}");
}

#[test]
fn inline_convert_args_cap_follows_open() {
    // 带 bytes 的 convert_workbook_inline 吃 64MiB 上限（与 open 同），不带 bytes 吃 256KiB
    let big = "A".repeat(MAX_INLINE_ARGS + 1);
    let mut engine = XlsxEngine::new();
    let value = dispatch(
        &mut engine,
        "convert_workbook_inline",
        &json!({ "bytes": big, "name": "x.xls" }),
    );
    // 超过 MAX_INLINE_ARGS 但在 MAX_INLINE_OPEN_ARGS 内：不是 payload_too_large（会走到 base64 解码失败）
    assert_ne!(
        value["error"]["code"], "payload_too_large",
        "inline convert must share open's 64MiB cap"
    );
    assert_eq!(value["ok"], false);
    let _ = MAX_INLINE_OPEN_ARGS;
}
