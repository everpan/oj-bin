//! oj-plugin-ffi 纯函数/未来句柄在根 crate 测试中的全分支覆盖
//!（插件 crate 自身 #[cfg(test)] 单测不随根 --lib 运行，根内调用才能计入覆盖率）。

use serde_json::json;

#[test]
fn ffi_strings_all_pure_branches() {
    use oj_plugin_ffi::strings::*;
    assert_eq!(split_segments("/a//b/"), vec!["a", "b"]);
    assert!(split_segments("///").is_empty());
    assert!(segments_match(&[], &[]));
    assert!(!segments_match(&[], &["a"]));
    assert!(segments_match(&["**"], &[]));
    assert!(segments_match(&["**"], &["a", "b"]));
    assert!(segments_match(&["a", "**", "c"], &["a", "b", "d", "c"]));
    assert!(!segments_match(&["a", "**", "c"], &["a", "b", "d"]));
    assert!(!segments_match(&["a", "b"], &["a"]));
    assert!(segments_match(&["a", "*"], &["a", "z"]));
    assert!(!segments_match(&["*"], &[]));
    let pats = vec!["/v1/*/user/**".to_string(), "/health".to_string()];
    assert!(path_matches(&pats, "/v1/a/user/x/y"));
    assert!(path_matches(&pats, "/health"));
    assert!(!path_matches(&pats, "/other"));

    assert_eq!(dsn_dialect("mysql://u@h/db"), "mysql");
    assert_eq!(dsn_dialect("postgres://u@h/db"), "postgres");
    assert_eq!(dsn_dialect("postgresql://u@h/db"), "postgres");
    assert_eq!(dsn_dialect("sqlite://f.db"), "sqlite");

    assert_eq!(redact_url("not-a-url"), "***");
    assert_eq!(redact_url("sqlite://file.db"), "sqlite://file.db");
    assert_eq!(
        redact_url("mysql://root:pw@host:3306/db"),
        "mysql://***@host:3306/db"
    );
    assert_eq!(
        redact_url("mysql://root:pw@host/db?ssl=1&Password=abc&x&token=t&apikey=k&pwd=z"),
        "mysql://***@host/db?ssl=1&Password=***&x&token=***&apikey=***&pwd=***"
    );
    assert_eq!(
        redact_url("postgres://u:p@h/db?PASSWD=1&secret=2&access_token=3"),
        "postgres://***@h/db?PASSWD=***&secret=***&access_token=***"
    );

    assert_eq!(redact_text("plain error no dsn"), "plain error no dsn");
    assert_eq!(
        redact_text("err mysql://u:pw@h:3306/db failed"),
        "err mysql://***@h:3306/db failed"
    );
    // scheme_start == pos（"://" 前紧邻非法 scheme 字符如空格）
    assert_eq!(
        redact_text("bad ://user@host tail"),
        "bad ://user@host tail"
    );
    // authority 无 @
    assert_eq!(redact_text("http://host:8080/x"), "http://host:8080/x");
    // 各终止分隔符（空白、?、#、'、"）与串尾 authority
    let s = r#"mysql://a@b?x=1 and http://c@d#f and redis://e@f"tail"#.to_string();
    let r = redact_text(&s);
    assert_eq!(
        r, r#"mysql://***@b?x=1 and http://***@d#f and redis://***@f"tail"#,
        "{r}"
    );
    assert_eq!(redact_text("tail mongo://u:p@h"), "tail mongo://***@h");

    assert_eq!(sqlstate_class(None), None);
    assert_eq!(sqlstate_class(Some("8")), None);
    assert_eq!(
        sqlstate_class(Some("08001")),
        Some(("connection", true, "close"))
    );
    assert_eq!(
        sqlstate_class(Some("0A000")),
        Some(("unsupported", false, "keep"))
    );
    assert_eq!(
        sqlstate_class(Some("23505")),
        Some(("constraint", false, "keep"))
    );
    assert_eq!(
        sqlstate_class(Some("40001")),
        Some(("timeout", true, "keep"))
    );
    assert_eq!(
        sqlstate_class(Some("42601")),
        Some(("syntax", false, "keep"))
    );
    assert_eq!(
        sqlstate_class(Some("53300")),
        Some(("capacity", true, "keep"))
    );
    assert_eq!(
        sqlstate_class(Some("57014")),
        Some(("cancelled", false, "keep"))
    );
    assert_eq!(sqlstate_class(Some("99999")), None);
}

#[test]
fn ffi_cellenv_and_jsint_all_branches() {
    use oj_plugin_ffi::cellenv::*;
    use oj_plugin_ffi::jsint::*;
    assert_eq!(encode("IN$ET.X A", &[0xff]), "$in_et_x_a:/w==");
    assert_eq!(decode("$inet:AQI="), Some(("inet", "AQI=")));
    assert_eq!(decode("plain"), None);
    assert_eq!(decode("$noclash"), None);
    assert_eq!(decode("$:AQI="), None);
    assert_eq!(decode("$IN:x"), None);

    let rows = vec![
        json!({"a": "$inet:AQI=", "c": "$geom:QQ==", "d": 1}),
        json!({"a": "$inet:ZZZ="}), // 同 col+type 去重
        json!("not an object"),
    ];
    let deg = degraded_of(&rows);
    assert_eq!(
        deg,
        vec![
            json!({"col": "a", "type": "inet"}),
            json!({"col": "c", "type": "geom"})
        ]
    );

    assert_eq!(
        marker_u64(&json!({"$oj$u64": "18446744073709551615"})),
        Some(u64::MAX)
    );
    assert_eq!(
        marker_u64(&json!({"$oj$u64": "18446744073709551616"})),
        None
    );
    assert_eq!(marker_u64(&json!({"$oj$u64": "-0"})), None);
    assert_eq!(marker_u64(&json!({"$oj$u64": ""})), None);
    assert_eq!(marker_u64(&json!({"$oj$u64": "-"})), None);
    assert_eq!(marker_u64(&json!({"$oj$u64": "-5"})), None);
    assert_eq!(marker_u64(&json!({"$oj$u64": "007"})), None);
    assert_eq!(marker_u64(&json!({"$oj$u64": 7})), None);
    assert_eq!(marker_u64(&json!([1])), None);
    assert_eq!(marker_i64(&json!({"$oj$i64": "-0"})), None);
    assert_eq!(
        reject_u64_markers(&[json!(1), json!({"$oj$i64":"5"})], "pg"),
        Ok(())
    );
    let err = reject_u64_markers(&[json!({"$oj$u64":"42"})], "sqlite only i64").unwrap_err();
    assert!(
        err.contains("42") && err.contains("sqlite only i64"),
        "{err}"
    );
}

#[test]
fn ffi_future_poll_take_free_and_catch_helpers() {
    use oj_plugin_ffi::{
        FfiFuture, catch_future, catch_value, catch_void, ready_err, ready_ok, spawn_ffi_future,
    };

    // 1) ready_ok：poll=1（含二次 poll 缓存分支）、take=Ok、二次 take=None 分支、free
    let f: FfiFuture = ready_ok(vec![1u8, 2]);
    assert_eq!((f.poll)(f.state), 1);
    assert_eq!((f.poll)(f.state), 1);
    let r1 = (f.take)(f.state);
    assert!(r1.is_ok());
    let r2 = (f.take)(f.state);
    assert!(r2.is_err(), "take twice must be Err");
    (f.free)(f.state);
    (f.free)(std::ptr::null_mut());

    // 2) ready_err：poll=-1、take=Err
    let f2 = ready_err("boom");
    assert_eq!((f2.poll)(f2.state), -1);
    assert!((f2.take)(f2.state).is_err());
    (f2.free)(f2.state);

    // 3) spawn_ffi_future：pending=0 → 完成后 Ok=1；以及 task panic 导致 oneshot Closed → poll=-1
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let f3 = spawn_ffi_future(&rt, async { Ok::<_, String>(b"hi".to_vec()) });
    // 任务尚未被调度：try_recv 返回 Empty → 0
    assert_eq!((f3.poll)(f3.state), 0);
    rt.block_on(async {
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
    });
    assert_eq!((f3.poll)(f3.state), 1);
    assert!((f3.take)(f3.state).is_ok());
    (f3.free)(f3.state);

    let f4 = spawn_ffi_future(&rt, async {
        tokio::task::yield_now().await;
        Err::<Vec<u8>, String>("work failed".into())
    });
    rt.block_on(async {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    });
    assert_eq!((f4.poll)(f4.state), -1);
    assert!((f4.take)(f4.state).is_err());
    (f4.free)(f4.state);

    // 4) catch_future 正常与 panic；catch_void 正常与 panic；catch_value 正常与 panic
    let f_ok = catch_future(|| ready_ok(vec![9u8]));
    assert_eq!((f_ok.poll)(f_ok.state), 1);
    (f_ok.free)(f_ok.state);
    let f_pan = catch_future(|| panic!("vtable boom"));
    assert_eq!((f_pan.poll)(f_pan.state), -1);
    assert!((f_pan.take)(f_pan.state).is_err());
    (f_pan.free)(f_pan.state);
    catch_void(|| {
        let _ = 1 + 1;
    });
    catch_void(|| panic!("void panic"));
    assert_eq!(catch_value(|| 7, 0), 7);
    assert_eq!(catch_value(|| -> i32 { panic!("val panic") }, 42), 42);
}
