use super::*;
use crate::bridge::fs::FsGrant;
use crate::bridge::module_loader::LoaderShared;
use crate::bridge::platform::{CommandResolver, ExecGrant, PlatformGrant, ResolvedCommand};
use crate::bridge::{Bridge, Extras, InMemoryKV, ModuleCtx, SchemaRegistry};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

#[test]
fn template_token_and_wrapped_error_branches() {
    assert!(template::parse_template("").is_err());
    assert!(template::parse_template("${raw:x} a").is_err());
    assert!(template::parse_template("/bin/echo a").is_err());
    for bad in [
        "echo ${raw:x",
        "echo ${${raw:x}}",
        "echo ${raw:x}${raw:y}",
        "echo ${rawx}",
        "echo ${raw:1bad}",
        "echo ${env:HOME}",
    ] {
        assert!(template::parse_template(bad).is_err(), "{bad}");
    }

    let tw = template::parse_template("echo --tag=${raw:tag}").unwrap();
    assert!(template::match_template(&tw, &["echo".into(), "%".into()]).is_err());
    assert!(template::match_template(&tw, &["echo".into(), "xx=hi".into()]).is_err());
    assert_eq!(
        template::match_template(&tw, &["echo".into(), "--tag=hi".into()]).unwrap()[0].1,
        "hi"
    );

    let tp = template::parse_template("cat --f=${path:file}").unwrap();
    assert_eq!(
        template::match_template(&tp, &["cat".into(), "--f=/tmp/a".into()]).unwrap()[0].0,
        "file"
    );

    // common_prefix_len 的 Wrapped 分支：同前缀多模板失配时按深度选原因
    let t1 = template::parse_template("cmd --a=${raw:x} tail1").unwrap();
    let t2 = template::parse_template("cmd --b=${raw:y} tail2").unwrap();
    let err =
        template::match_all(&[t1, t2], &["cmd".into(), "--a=v".into(), "bad".into()]).unwrap_err();
    assert!(matches!(err, template::MatchError::NoMatch { .. }));

    let e0 = template::match_all(&[], &["cmd".into()]).unwrap_err();
    assert!(format!("{e0:?}").contains("no authorized exec templates"));
    assert!(template::parse_template("cmd \\win").is_ok());
}

#[tokio::test(flavor = "current_thread")]
async fn run_managed_covers_stdin_timeout_and_output_limit() {
    let mut cmd = tokio::process::Command::new("/bin/cat");
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let r = run_managed(&mut child, Some("hello-stdin"), 5_000)
        .await
        .unwrap();
    assert_eq!(r.code, 0);
    assert_eq!(r.stdout, "hello-stdin");

    let mut cmd2 = tokio::process::Command::new("/bin/sleep");
    cmd2.arg("5")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0);
    let mut child2 = cmd2.spawn().unwrap();
    let e2 = run_managed(&mut child2, None, 80).await.unwrap_err();
    assert!(e2.contains("timed out"), "{e2}");
    kill_tree(&mut child2);
    let _ = tokio::time::timeout(Duration::from_secs(5), child2.wait()).await;

    let mut cmd3 = tokio::process::Command::new("/bin/sh");
    cmd3.args(["-c", "yes x | head -c 11000000"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0);
    let mut child3 = cmd3.spawn().unwrap();
    let e3 = run_managed(&mut child3, None, 20_000).await.unwrap_err();
    assert!(!e3.is_empty(), "{e3}");
    kill_tree(&mut child3);
    let _ = tokio::time::timeout(Duration::from_secs(5), child3.wait()).await;
}

fn make_mod_bridge(
    base: &Path,
    jail: &Path,
    mod_dirs: &[(&str, &str)],
    api_js: &str,
    per: Vec<(String, Vec<String>)>,
    exec_on: bool,
) -> Bridge {
    let mut map = HashMap::new();
    for (dir_name, mod_name) in mod_dirs {
        let dir = base.join(dir_name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("api.js"), api_js).unwrap();
        map.insert(
            dir.to_string_lossy().into_owned(),
            ModuleCtx {
                name: (*mod_name).to_string(),
                version: "0.1.0".into(),
                deps: Arc::new(HashSet::new()),
                db: None,
            },
        );
    }
    let per_map: BTreeMap<String, (Vec<String>, Vec<String>)> =
        per.into_iter().map(|(k, v)| (k, (v, Vec::new()))).collect();
    let resolver: CommandResolver = Arc::new(|name: &str| match name {
        "echo" => Ok(ResolvedCommand {
            prog: PathBuf::from("/bin/echo"),
            fixed: vec![],
        }),
        "cat" | "catp" => Ok(ResolvedCommand {
            prog: PathBuf::from("/bin/cat"),
            fixed: vec![],
        }),
        "ghostbin" => Ok(ResolvedCommand {
            prog: PathBuf::from("/tmp/oj-no-such-bin-zz999"),
            fixed: vec![],
        }),
        other => Err(format!("resolver rejected {other}")),
    });
    let exec_grant = if exec_on {
        Some(Arc::new(ExecGrant::with_resolver(per_map, resolver)))
    } else {
        None
    };
    Bridge::with_dbs_and_loader(
        HashMap::new(),
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        Some(Arc::new(LoaderShared {
            project_root: base.to_path_buf(),
            ts: false,
        })),
        Extras {
            fs: Some(Arc::new(FsGrant::new(jail, false).unwrap())),
            platform: Some(Arc::new(
                PlatformGrant::new(vec![], &[], Some(jail)).unwrap(),
            )),
            exec: exec_grant,
            modules: Arc::new(map),
            ..Default::default()
        },
    )
}

#[tokio::test(flavor = "current_thread")]
async fn prepare_exec_via_js_covers_all_token_and_gate_arms() {
    let pid = std::process::id();
    let base = std::env::temp_dir().join(format!("oj-exec-x-base-{pid}"));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let jail_dir = std::env::temp_dir().join(format!("oj-exec-x-jail-{pid}"));
    let _ = std::fs::remove_dir_all(&jail_dir);
    std::fs::create_dir_all(&jail_dir).unwrap();
    let jail = jail_dir.canonicalize().unwrap();
    std::fs::write(jail.join("in.txt"), b"jail-in").unwrap();

    let api_js = r#"
const probe = async (argv) => { try { const r = await exec.run(argv); return json.ok({ out: r.stdout }); } catch (e) { return json.ok({ err: String(e) }); } };
export default {
  lit: () => probe(["echo", "hello"]),
  wrapRaw: () => probe(["echo", "--tag=hi"]),
  wrapPath: () => probe(["echo", "--p=__JAIL__/in.txt"]),
  pathOk: () => probe(["catp", "__JAIL__/in.txt"]),
  pathOut: () => probe(["catp", "__OUT__"]),
  rawDash: () => probe(["echo", "-n"]),
  rawAbs: () => probe(["sh", "-c", "/abs"]),
  ambig: () => probe(["sh", "-c", "echo hi"]),
  resFail: () => probe(["unknowncmd", "x"]),
  spawnFail: () => probe(["ghostbin", "x"]),
  noMatch: () => probe(["missingcmd"]),
};
"#
    .replace("__JAIL__", &jail.display().to_string())
    .replace("__OUT__", &std::env::temp_dir().display().to_string());

    let per = vec![
        (
            "worker".to_string(),
            vec![
                "echo ${raw:msg}".to_string(),
                "echo --tag=${raw:tag}".to_string(),
                "echo --p=${path:file}".to_string(),
                "catp ${path:file}".to_string(),
                "sh -c ${raw:s}".to_string(),
                "sh -c ${raw:t}".to_string(),
                "unknowncmd ${raw:x}".to_string(),
                "ghostbin ${raw:x}".to_string(),
            ],
        ),
        ("badmod".to_string(), vec!["echo ${env:HOME}".to_string()]),
    ];
    let b = make_mod_bridge(
        &base,
        &jail,
        &[
            ("worker", "worker"),
            ("badmod", "badmod"),
            ("ungranted", "ungranted"),
        ],
        &api_js,
        per,
        true,
    );
    let dur = Duration::from_secs(30);
    let api = base.join("worker/api.js");
    macro_rules! expect_ok {
        ($h:expr, $fut:expr, $sub:expr) => {{
            let cap = $fut.await.unwrap();
            let v: serde_json::Value = serde_json::from_slice(&cap.body).unwrap();
            assert_eq!(v["code"], 0, "{}: {v}", $h);
            if !$sub.is_empty() {
                assert!(
                    v["data"]["out"].as_str().unwrap_or("").contains($sub),
                    "{}: {v}",
                    $h
                );
            }
        }};
    }
    expect_ok!(
        "lit",
        b.run_module(&api, "lit", Default::default(), dur),
        "hello"
    );
    expect_ok!(
        "wrapRaw",
        b.run_module(&api, "wrapRaw", Default::default(), dur),
        "--tag=hi"
    );
    expect_ok!(
        "wrapPath",
        b.run_module(&api, "wrapPath", Default::default(), dur),
        "in.txt"
    );
    expect_ok!(
        "pathOk",
        b.run_module(&api, "pathOk", Default::default(), dur),
        "jail-in"
    );

    for (h, sub) in [
        ("pathOut", "path:file"),
        ("rawDash", "rejects option-like"),
        ("rawAbs", "rejects absolute-form"),
        ("ambig", "ambiguous"),
        ("resFail", "resolve failed"),
        ("spawnFail", "spawn failed"),
        ("noMatch", "mismatch"),
    ] {
        let cap = b
            .run_module(&api, h, Default::default(), dur)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&cap.body).unwrap();
        let err = v["data"]["err"].as_str().unwrap_or("");
        assert!(err.contains(sub), "{h} want '{sub}' got: {v}");
    }

    let bad_api = base.join("badmod/api.js");
    let cap = b
        .run_module(&bad_api, "lit", Default::default(), dur)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&cap.body).unwrap();
    assert!(
        v["data"]["err"]
            .as_str()
            .unwrap_or("")
            .contains("template parse failed"),
        "{v}"
    );

    let ung_api = base.join("ungranted/api.js");
    let cap = b
        .run_module(&ung_api, "lit", Default::default(), dur)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&cap.body).unwrap();
    assert!(
        v["data"]["err"]
            .as_str()
            .unwrap_or("")
            .contains("is not authorized for exec"),
        "{v}"
    );

    // exec None -> NotCapable not configured；run_with 无 module -> ownership
    let b_noexec = make_mod_bridge(
        &base.join("ne"),
        &jail,
        &[("worker", "worker")],
        &api_js,
        per_empty(),
        false,
    );
    let cap = b_noexec
        .run_module(
            &base.join("ne/worker/api.js"),
            "lit",
            Default::default(),
            dur,
        )
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&cap.body).unwrap();
    assert!(
        v["data"]["err"]
            .as_str()
            .unwrap_or("")
            .contains("exec not configured"),
        "{v}"
    );

    // 用全新桥的 run_with 覆盖 module None（避免与同一桥 run_module 池上下文交叉）
    let b_plain = make_mod_bridge(
        &base.join("plain"),
        &jail,
        &[("worker", "worker")],
        &api_js,
        per_empty(),
        true,
    );
    let cap = b_plain
        .run_with(
            "exec.run(['echo','x']).catch(e => String(e)).then(m => json.ok(m))",
            Default::default(),
        )
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&cap.body).unwrap();
    assert!(
        v["data"]
            .as_str()
            .unwrap_or("")
            .contains("requires module ownership"),
        "{v}"
    );
}

fn per_empty() -> Vec<(String, Vec<String>)> {
    vec![("worker".to_string(), vec!["echo ${raw:msg}".to_string()])]
}
