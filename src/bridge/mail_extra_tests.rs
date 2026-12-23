use super::*;

#[test]
fn mime_by_ext_covers_all_arms() {
    let cases = [
        ("pdf", "application/pdf"),
        ("txt", "text/plain"),
        ("log", "text/plain"),
        ("csv", "text/csv"),
        ("json", "application/json"),
        ("xml", "application/xml"),
        ("html", "text/html"),
        ("htm", "text/html"),
        ("md", "text/markdown"),
        ("png", "image/png"),
        ("jpg", "image/jpeg"),
        ("jpeg", "image/jpeg"),
        ("gif", "image/gif"),
        ("webp", "image/webp"),
        ("svg", "image/svg+xml"),
        ("zip", "application/zip"),
        ("gz", "application/gzip"),
        ("eml", "message/rfc822"),
        ("doc", "application/msword"),
        (
            "docx",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        ),
        ("xls", "application/vnd.ms-excel"),
        (
            "xlsx",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        ),
        ("ppt", "application/vnd.ms-powerpoint"),
        (
            "pptx",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        ),
    ];
    for (ext, want) in cases {
        assert_eq!(mime_by_ext(ext), Some(want), "{ext}");
    }
    assert_eq!(mime_by_ext("PDF"), None);
    assert_eq!(mime_by_ext("bin"), None);
}

#[test]
fn validate_request_covers_normalization_and_rejections() {
    let cfg = MailConfig::from_value(&serde_json::json!({
        "default": {"allowed_from": ["@b.com"], "allowed_recipients": ["@d.com","@e.com","@f.com","@g.com","@h.com"]},
        "strict": {
            "allowed_from": ["sender@example.com"],
            "allowed_recipients": ["rcpt@example.com"]
        }
    })).unwrap();
    assert!(MailConfig::empty().profile("default").is_none());

    let mut non_obj = serde_json::json!(42);
    assert!(validate_request("default", &mut non_obj, &cfg, MailMode::Send).is_err());

    let mut unknown_key = serde_json::json!({"from":"a@b.com","to":["c@d.com"],"text":"hi"});
    assert!(validate_request("nope", &mut unknown_key, &cfg, MailMode::Send).is_err());

    for bad in [
        serde_json::json!({"to":["c@d.com"],"text":"hi"}),
        serde_json::json!({"from":"not-an-addr","to":["c@d.com"],"text":"hi"}),
        serde_json::json!({"from":123,"to":["c@d.com"],"text":"hi"}),
        serde_json::json!({"from":"a@b.com","text":"hi"}),
        serde_json::json!({"from":"a@b.com","to":"c@d.com","text":"hi"}),
        serde_json::json!({"from":"a@b.com","to":[1],"text":"hi"}),
        serde_json::json!({"from":"a@b.com","to":["bad"],"text":"hi"}),
        serde_json::json!({"from":"a@b.com","to":["c@d.com"],"text":123}),
        serde_json::json!({"from":"a@b.com","to":["c@d.com"],"html":123}),
        serde_json::json!({"from":"a@b.com","to":["c@d.com"],"subject":123}),
    ] {
        let mut r = bad;
        assert!(
            validate_request("default", &mut r, &cfg, MailMode::Send).is_err(),
            "{r}"
        );
    }

    let mut ok = serde_json::json!({
        "from":"a@b.com","to":["c@d.com"],"cc":["e@f.com"],"bcc":["g@h.com"],
        "subject":"hello\r\n world","text":"body",
        "headers":{"X-Custom":"v\r\nx","To":"evil@x.com"}
    });
    let err = validate_request("default", &mut ok, &cfg, MailMode::Send).unwrap_err();
    assert!(err.contains("不允许覆盖"), "{err}");

    let mut ok2 = serde_json::json!({
        "from":"a@b.com","to":["c@d.com"],"cc":["e@f.com"],"bcc":["g@h.com"],
        "subject":"hello\r\n world","text":"body","raw":"",
        "headers":{"X-Custom":"v\r\nx","to ":1}
    });
    // "to " 不在 STRUCTURED_HEADERS 或 strip_crlf 后触发——换普通自定义头确保 Ok
    ok2["headers"] = serde_json::json!({"X-Custom":"v\r\nx"});
    let refs = validate_request("default", &mut ok2, &cfg, MailMode::Send).unwrap();
    assert!(refs.is_empty());
    assert!(ok2.get("raw").is_none());
    assert_eq!(ok2["subject"], "hello world");
    assert_eq!(ok2["headers"]["X-Custom"], "vx");
    assert!(ok2["to"].is_array() && ok2["cc"].is_array() && ok2["bcc"].is_array());

    let mut hnull =
        serde_json::json!({"from":"a@b.com","to":["c@d.com"],"html":"<b>x</b>","headers":null});
    assert!(validate_request("default", &mut hnull, &cfg, MailMode::Send).is_ok());
    assert!(hnull.get("headers").is_none());
    let mut hbad = serde_json::json!({"from":"a@b.com","to":["c@d.com"],"text":"x","headers":[]});
    assert!(validate_request("default", &mut hbad, &cfg, MailMode::Send).is_err());
    let mut hval =
        serde_json::json!({"from":"a@b.com","to":["c@d.com"],"text":"x","headers":{"X":1}});
    assert!(validate_request("default", &mut hval, &cfg, MailMode::Send).is_err());

    // raw 模式矩阵
    for bad in [
        serde_json::json!({"from":"a@b.com","to":["c@d.com"]}),
        serde_json::json!({"from":"a@b.com","to":["c@d.com"],"raw":""}),
        serde_json::json!({"from":"a@b.com","to":["c@d.com"],"raw":"MIME","attachments":[{"filename":"a.txt","path":"a.txt"}]}),
        serde_json::json!({"from":"a@b.com","to":["c@d.com"],"raw":"MIME","headers":{"X":"1"}}),
    ] {
        let mut r = bad;
        assert!(
            validate_request("default", &mut r, &cfg, MailMode::Raw).is_err(),
            "{r}"
        );
    }
    let mut raw_ok =
        serde_json::json!({"from":"a@b.com","to":["c@d.com"],"raw":"MIME","attachments":null});
    assert!(
        validate_request("default", &mut raw_ok, &cfg, MailMode::Raw)
            .unwrap()
            .is_empty()
    );
    let mut nonraw_with_raw =
        serde_json::json!({"from":"a@b.com","to":["c@d.com"],"text":"x","raw":"MIME"});
    assert!(validate_request("default", &mut nonraw_with_raw, &cfg, MailMode::Send).is_err());

    // 白名单命中与拒绝
    let mut wl_ok =
        serde_json::json!({"from":"sender@example.com","to":["rcpt@example.com"],"text":"x"});
    assert!(validate_request("strict", &mut wl_ok, &cfg, MailMode::Send).is_ok());
    let mut wl_from_bad =
        serde_json::json!({"from":"other@example.com","to":["rcpt@example.com"],"text":"x"});
    assert!(validate_request("strict", &mut wl_from_bad, &cfg, MailMode::Send).is_err());
    let mut wl_rcpt_bad =
        serde_json::json!({"from":"sender@example.com","to":["other@example.com"],"text":"x"});
    assert!(validate_request("strict", &mut wl_rcpt_bad, &cfg, MailMode::Send).is_err());

    // 缺正文 vs 带附件
    let mut no_body = serde_json::json!({"from":"a@b.com","to":["c@d.com"]});
    assert!(validate_request("default", &mut no_body, &cfg, MailMode::Send).is_err());
    let mut with_att = serde_json::json!({
        "from":"a@b.com","to":["c@d.com"],
        "attachments":[{"filename":"a.txt","path":"docs/a.txt","mime":"text/plain"}]
    });
    let refs = validate_request("default", &mut with_att, &cfg, MailMode::Send).unwrap();
    assert_eq!(refs.len(), 1);
    assert!(matches!(refs[0].src, AttSrc::Path(_)));
    let mut blob_att = serde_json::json!({
        "from":"a@b.com","to":["c@d.com"],
        "attachments":[{"filename":"b.pdf","blobKey":"k1"}]
    });
    let refs2 = validate_request("default", &mut blob_att, &cfg, MailMode::Send).unwrap();
    assert!(matches!(refs2[0].src, AttSrc::Blob { .. }));

    // parse_attachment_refs 直接错误分支
    for bad in [
        serde_json::json!("not-array"),
        serde_json::json!([1]),
        serde_json::json!([{"filename":1}]),
        serde_json::json!([{"path":"x"}]),
        serde_json::json!([{"filename":"a","mime":1,"path":"x"}]),
        serde_json::json!([{"filename":"a","blobKey":"k","path":"x"}]),
    ] {
        assert!(parse_attachment_refs(&bad).is_err(), "{bad}");
    }
    assert!(
        parse_attachment_refs(&serde_json::Value::Null)
            .unwrap()
            .is_empty()
    );
}
