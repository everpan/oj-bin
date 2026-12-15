//! supervisor 单元测试（v0.2.3 自 mod.rs 拆出）。源码守卫用例经
//! `include_str!("mod.rs")` 检查主循环源码——needle 断言勿在本文件自匹配。

use super::*;

#[test]
fn given_forbidden_or_invalid_patch_when_build_candidate_then_rejected_without_mutating_base() {
    // Given: 已生效文档与禁改段 / 非法类型补丁
    let base = serde_json::json!({"vars": {"A": "1"}});
    let bad_sec = vec![("mounts".into(), Some(serde_json::json!([])))];
    let bad_val = vec![(
        "server".into(),
        Some(serde_json::json!({"port": "not-a-port"})),
    )];
    let reset_vars = vec![("vars".into(), None)];

    // When / Then: 禁改段与非法类型拒绝，base 不变；墓碑移除该段
    assert!(build_candidate_doc(&base, &bad_sec, Path::new("."), None).is_err());
    assert!(build_candidate_doc(&base, &bad_val, Path::new("."), None).is_err());
    let (next, cfg) = build_candidate_doc(&base, &reset_vars, Path::new("."), None).unwrap();
    assert_eq!(base, serde_json::json!({"vars": {"A": "1"}}));
    assert_eq!(next, serde_json::json!({}));
    assert!(cfg.vars.is_empty());
}

#[test]
fn given_supervisor_module_when_check_platform_gates_then_unix_not_compiled_on_windows() {
    // 防护用例：批量替换曾把 #[cfg(unix)] 改成 #[cfg(any(unix, windows))]，
    // 使 Windows 同时编译 unix.rs 与 windows.rs（30 个重复/缺失符号错误）。
    // Windows checkout 默认 CRLF，先归一化换行再断言。
    let src = include_str!("mod.rs").replace("\r\n", "\n");
    let src = src.as_str();
    assert!(src.contains("#[cfg(unix)]\npub mod unix;"));
    assert!(src.contains("#[cfg(windows)]\npub mod windows;"));
    assert!(src.contains("#[cfg(unix)]\nuse unix as plat;"));
    assert!(src.contains("#[cfg(windows)]\nuse windows as plat;"));
    assert!(src.contains("#[cfg(not(any(unix, windows)))]\npub async fn run"));
}

#[test]
fn given_supervisor_module_when_waiting_events_then_no_try_recv_erases_idle_to_none() {
    // 防护用例（U11 定稿形态）：事件等待只用阻塞 recv——旧版 tick 臂曾用
    // try_recv 后直接 .ok() 把通道空闲（Empty）抹成 None → 命中 `None => break`
    // → 空闲 2s 静默停机。needle 逐段拼接，避免 include_str 自匹配本用例源码。
    let src = include_str!("mod.rs").replace("\r\n", "\n");
    let banned = format!("rx.{}().{}()", "try_recv", "ok");
    assert!(
        !src.contains(&banned),
        "事件等待禁止 try_recv + .ok()（把空闲抹成 None = 空闲即停机回归）"
    );
}
