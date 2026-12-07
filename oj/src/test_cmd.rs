//! `oj test` 子命令：进程内真实 deno_core 运行时跑 sample/tests/*.test.ts。
//!
//! 钉线程模型（修正 #9）：dedicated OS 线程 + `current_thread().enable_all()` tokio runtime；
//! `JsRuntime` 是 `!Send`，不跨线程 spawn。extensions = [bridge_ext（真实全局 + StableState），
//! oj_test_ext（client 全局 + 测试框架 + op_client_dispatch）]；OpState 注入
//! `Arc<dyn ClientTransport>`（即 App）。逐个加载 *.test.ts 注册用例 → `__runTests()`
//! 跑全部 → 读 `__testSummary` 打印 TAP/vitest 风格摘要。返回退出码（修正 #13：不在运行时内 exit）。

#![allow(clippy::explicit_counter_loop)]

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use deno_core::{
    JsRuntime, ModuleLoader, ModuleSpecifier, PollEventLoopOptions, RuntimeOptions, v8,
};
use only_js::bridge::OjModuleLoader;
use only_js::bridge::{bridge_ext_init, patch_fs_loaded_sources, ws_client_extensions};
use tokio::runtime::Builder as TokioBuilder;

use crate::app::{App, ClientTransport, ResourceProfiles};
use crate::args::TestArgs;
use crate::serve_cmd::{AppConfig, load_app_config};
use crate::test_ext::oj_test_ext_init;

/// Rust 侧测试结果汇总（serde_v8 从 JS `__testSummary` 反序列化）。
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct TestSummary {
    total: usize,
    passed: usize,
    failed: usize,
    tests: Vec<TestResult>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct TestResult {
    suite: Option<String>,
    name: String,
    ok: bool,
    error: Option<String>,
}

/// 递归收集 dir 下 *.test.ts（`_` 前缀目录跳过——私有/共享代码不放用例）。
fn collect_test_files(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let p = entry?.path();
        if p.is_dir() {
            let private = p
                .file_name()
                .map(|n| n.to_string_lossy().starts_with('_'))
                .unwrap_or(false);
            if !private {
                collect_test_files(&p, out)?;
            }
        } else if p
            .file_name()
            .map(|n| n.to_string_lossy().ends_with(".test.ts"))
            .unwrap_or(false)
        {
            out.push(p);
        }
    }
    Ok(())
}

/// 入口：解析配置 → 钉线程起 runtime → 跑用例 → 返回退出码。
pub fn run(a: TestArgs) -> Result<i32, String> {
    let loaded = load_app_config(
        a.config.as_deref(),
        a.site.as_deref(),
        a.dir.as_deref(),
        a.base.as_deref(),
        // test 无需配置文件（无后端执行），未找到 config 时静默回落内置默认。
        false,
        a.module_root.as_deref(),
    )?;
    let AppConfig {
        cfg,
        top,
        config_dir,
        dir,
        module_index,
        ..
    } = loaded;
    // test 强依赖 api 目录（用例针对 handler；无「纯静态」形态）。
    if !dir.is_dir() {
        return Err(format!(
            "service dir not found: {}（src 源码树或 oj build 产物 dist）",
            dir.display()
        ));
    }

    // 测试用例目录：绝对路径原样；相对 → 相对 config_dir（项目根）。
    let tests_dir = a.tests.clone().unwrap_or_else(|| "tests".into());
    let tests_path = if Path::new(&tests_dir).is_absolute() {
        PathBuf::from(&tests_dir)
    } else {
        config_dir.join(&tests_dir)
    };
    // ModuleSpecifier::from_file_path 要求绝对路径；config_dir 可能是相对路径，故绝对化。
    let tests_path = std::fs::canonicalize(&tests_path)
        .map_err(|e| format!("tests dir not found: {} ({e})", tests_path.display()))?;

    // 收集 *.test.ts（递归；`_` 前缀目录跳过——与路由私有目录约定一致；
    // 按路径全排序，稳定顺序）。
    let mut files: Vec<PathBuf> = Vec::new();
    collect_test_files(&tests_path, &mut files)
        .map_err(|e| format!("read {}: {e}", tests_path.display()))?;
    files.sort();
    if files.is_empty() {
        return Err(format!("no *.test.ts found in {}", tests_path.display()));
    }

    // 默认库（v0.1.20）：`--db` 显式优先；否则声明了 `db.test` 就走它——测试写在开发库
    // 上会读到非种子数据、甚至写坏开发库。两者都没有则打 WARN 继续跑 default（不静默）。
    let db_override = match a.db.clone() {
        Some(name) => Some(name),
        None if cfg.db.contains_key("test") => Some("test".into()),
        None => {
            eprintln!(
                "warn: oj test 未指定测试库（config 无 db.test，也未给 --db）\
                 —— 用例将跑在 db.default（开发库）上"
            );
            None
        }
    };
    if let Some(o) = &db_override {
        eprintln!("oj test: using db {o:?}（migrate/seed/fixtures 一并跟随）");
    }
    // 其余资源根 key 的默认 profile 选择（--redis/--blob/--es/--broker/--kafka/--rabbit）；
    // 缺省 default，未声明 fail-fast（装配层统一校验）。db 走上面 db_override 的测试特例
    // （字面 default 请求期重定向），其余轴在装配期把选中 profile 烘焙为 default 别名。
    let profiles = ResourceProfiles {
        db: db_override.clone(),
        redis: a.redis.clone(),
        blob: a.blob.clone(),
        es: a.es.clone(),
        broker: a.broker.clone(),
        kafka: a.kafka.clone(),
        rabbit: a.rabbit.clone(),
    };

    // 钉线程：JsRuntime 是 !Send，必须待在同一 OS 线程。
    let fmt = a.format.clone().unwrap_or_else(|| "human".into());
    let out = a.output.clone();
    let anonymous = a.anonymous;
    let handle = std::thread::Builder::new()
        .name("oj-test".into())
        .spawn(move || {
            let rt = TokioBuilder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("test runtime: {e}"))?;
            rt.block_on(async move {
                // 槽位 None：oj test 无热更执行器（`server.reloadConfig` 报
                // reload not available，fail-closed）。
                let app = App::from_config(
                    cfg,
                    &top,
                    &config_dir,
                    true,
                    &profiles,
                    None,
                    None,
                    module_index,
                )
                .await?;
                run_on_runtime(app, &files, &fmt, out.as_deref(), anonymous).await
            })
        })
        .map_err(|e| format!("spawn test thread: {e}"))?;

    handle
        .join()
        .map_err(|_| "test thread panicked".to_string())?
}

/// 在专用 runtime 上加载并跑全部测试文件。
/// format: human（默认，可读摘要）/ tap / junit / json；output: 报告落盘文件（省略=stdout）。
async fn run_on_runtime(
    app: App,
    files: &[PathBuf],
    format: &str,
    output: Option<&str>,
    anonymous: bool,
) -> Result<i32, String> {
    let start = Instant::now();
    let stable = app.stable();
    let loader = stable.loader.clone();
    let module_loader: Option<Rc<dyn ModuleLoader>> = loader.map(|inner| {
        Rc::new(OjModuleLoader {
            inner,
            module_index: stable.module_index.clone(),
        }) as Rc<dyn ModuleLoader>
    });

    // bootstrap.js 顶部静态 import ext:deno_websocket/...，缺模块会让 boot
    // 求值失败——与生产 runtime 同步拼装 WS 客户端扩展面。
    let mut extensions = ws_client_extensions();
    extensions.push(bridge_ext_init(stable.clone()));
    extensions.push(oj_test_ext_init());
    // deno_* 扩展以构建机绝对路径声明 JS；进 runtime 前统一换为内嵌源码，
    // 否则在非构建机上 JsRuntime 初始化即 ENOENT。
    patch_fs_loaded_sources(&mut extensions);

    // PR-4：与生产 runtime 同源的单 isolate 堆限额（超限 terminate，测试失败带 OOM 文案）。
    let create_params = stable
        .js_heap_limit
        .map(only_js::bridge::heap_create_params);
    let mut rt = JsRuntime::new(RuntimeOptions {
        extensions,
        module_loader,
        create_params,
        ..Default::default()
    });
    if let Some(limit) = stable.js_heap_limit {
        only_js::bridge::install_heap_limit_callback(&mut rt, limit);
    }

    // 注入 ClientTransport（App 自身）。op_client_dispatch 经 OpState 取用；
    // Arc<App> 另存一份给 client.ws（op_client_ws_* 惰性 axum::serve 走 router()）。
    let app = Arc::new(app);
    {
        let op_state = rt.op_state();
        let mut st = op_state.borrow_mut();
        st.put(app.clone());
        st.put(app as Arc<dyn ClientTransport>);
        // `oj test --anonymous`：测试请求按匿名请求授信（公开面 handler 可测）。
        st.put(crate::test_ext::TestAnonymous(anonymous));
        // client.ws 状态（连接表 + 最后一帧槽位 + 惰性端口）。
        st.put(crate::test_ext::ClientWs::default());
    }
    // ext_boot：`oj test` 不走 RuntimePool（直接建 JsRuntime），故在此补跑一次，
    // 否则 *.test.ts 看不到 boot 注入的全局，与生产行为分叉。
    if let Some(spec) = stable.boot.as_deref() {
        only_js::bridge::boot_runtime(&mut rt, spec)
            .await
            .map_err(|e| format!("ext_boot: {e}"))?;
    }
    // worker plane 锚点（v0.1.150 P1a T5）：测试文件全量注册后统一执行，逐文件锚
    // 会过期——以 CWD 为 `new Worker` spec 的 base_dir（manager 已随 assemble_backend
    // 注入 stable.work，经 from_config 同源）。
    {
        let st = rt.op_state();
        st.borrow_mut()
            .borrow_mut::<only_js::bridge::ReqState>()
            .base_dir = std::env::current_dir().ok();
    }

    // 逐个加载 *.test.ts（side esm），执行其顶层 describe/it 完成用例注册。
    let mut seq: u64 = 0;
    for f in files {
        let spec = ModuleSpecifier::from_file_path(f)
            .map_err(|_| format!("bad test path: {}", f.display()))?;
        let code = format!("await import(\"{spec}\");\n");
        let driver_spec = ModuleSpecifier::parse(&format!("file:///oj/test/{}.js", seq))
            .map_err(|e| e.to_string())?;
        seq += 1;
        let id = rt
            .load_side_es_module_from_code(&driver_spec, code)
            .await
            .map_err(|e| format!("load test {}: {e}", f.display()))?;
        let eval = rt.mod_evaluate(id);
        rt.run_event_loop(PollEventLoopOptions::default())
            .await
            .map_err(|e| format!("run test {}: {e}", f.display()))?;
        eval.await
            .map_err(|e| format!("test {}: {e}", f.display()))?;
    }

    // 运行全部已注册用例（client 调用在此触发真实 oneshot 派发）。
    let run_spec = ModuleSpecifier::parse("file:///oj/test/__run.js").map_err(|e| e.to_string())?;
    let run_code = "await globalThis.__runTests();\n";
    let id = rt
        .load_side_es_module_from_code(&run_spec, run_code)
        .await
        .map_err(|e| format!("run tests: {e}"))?;
    let eval = rt.mod_evaluate(id);
    rt.run_event_loop(PollEventLoopOptions::default())
        .await
        .map_err(|e| format!("run tests event loop: {e}"))?;
    eval.await.map_err(|e| format!("run tests eval: {e}"))?;

    // 读 __testSummaryJson（JS 对象 → JSON 字符串 → serde_json 反序列化）。
    // serde_v8::from_v8 / to_rust_string_lossy 都要求 context-bound scope
    // （PinnedRef<HandleScope<Context>>），故按 deno_core scope! 模式构建 ContextScope
    // （修正 #14：避免在 contextless scope 上调用需要 context 的 API）。
    let global = rt
        .execute_script("read_summary", "globalThis.__testSummaryJson")
        .map_err(|e| format!("read summary: {e}"))?;
    let context_global = rt.main_context();
    let isolate = &mut *rt.v8_isolate();
    let mut handle_scope = v8::HandleScope::new(isolate);
    let mut handle_scope = {
        let p = unsafe { std::pin::Pin::new_unchecked(&mut handle_scope) };
        p.init()
    };
    let handle_scope = &mut handle_scope;
    let context = v8::Local::new(handle_scope, context_global);
    let context_scope = v8::ContextScope::new(handle_scope, context);
    let local = v8::Local::<v8::Value>::new(&context_scope, global);
    let json = local.to_rust_string_lossy(&context_scope);
    let summary: TestSummary =
        serde_json::from_str(&json).map_err(|e| format!("deserialize summary: {e}"))?;

    let elapsed = start.elapsed();
    emit_report(format, output, &summary, files.len(), elapsed);
    Ok(if summary.failed > 0 { 1 } else { 0 })
}

/// 按 format 输出报告。human 直接打印可读摘要；tap/junit/json 为 CI 机器可读格式，
/// 经 --output 落盘或打到 stdout（machine 格式不在 stdout 混排人类摘要，避免破坏解析）。
fn emit_report(
    format: &str,
    output: Option<&str>,
    summary: &TestSummary,
    files: usize,
    elapsed: std::time::Duration,
) {
    let report = match format {
        "tap" => to_tap(summary),
        "junit" => to_junit(summary, elapsed),
        "json" => serde_json::to_string_pretty(summary).unwrap_or_default(),
        _ => {
            // human（默认）：保留原有可读摘要。
            println!("oj test: {} files, {} tests", files, summary.total);
            for t in &summary.tests {
                let tag = if t.ok { "ok  " } else { "FAIL" };
                let suite = t.suite.as_deref().unwrap_or("");
                println!("  {tag}  {suite} > {}", t.name);
                if let Some(err) = &t.error {
                    for line in err.lines() {
                        println!("        {line}");
                    }
                }
            }
            println!("result: {}/{} passed", summary.passed, summary.total);
            return;
        }
    };

    match output {
        Some(path) => match std::fs::write(path, &report) {
            Ok(()) => println!("oj test: report ({format}) written to {path}"),
            Err(e) => eprintln!("oj test: write report {path}: {e}"),
        },
        None => println!("{report}"),
    }
}

/// TAP 13：1..N + ok/not ok，失败附 YAML 诊断。
fn to_tap(s: &TestSummary) -> String {
    let mut out = String::new();
    out.push_str("TAP version 13\n");
    out.push_str(&format!("1..{}\n", s.total));
    for (i, t) in s.tests.iter().enumerate() {
        let n = i + 1;
        let suite = t.suite.as_deref().unwrap_or("");
        let desc = if suite.is_empty() {
            t.name.clone()
        } else {
            format!("{suite} > {}", t.name)
        };
        if t.ok {
            out.push_str(&format!("ok {n} - {desc}\n"));
        } else {
            out.push_str(&format!("not ok {n} - {desc}\n"));
            out.push_str("  ---\n");
            out.push_str("  error: |\n");
            let err = t.error.as_deref().unwrap_or("(no message)");
            for line in err.lines() {
                out.push_str(&format!("    {line}\n"));
            }
            out.push_str("  ...\n");
        }
    }
    out
}

/// JUnit XML：按 suite 分组；文本做 XML 转义。time 用总耗时（秒，三位小数）。
fn to_junit(s: &TestSummary, elapsed: std::time::Duration) -> String {
    let time = format!("{:.3}", elapsed.as_secs_f64());
    let mut suites: std::collections::BTreeMap<String, Vec<&TestResult>> =
        std::collections::BTreeMap::new();
    for t in &s.tests {
        suites
            .entry(t.suite.clone().unwrap_or_else(|| "root".into()))
            .or_default()
            .push(t);
    }
    let mut out = String::new();
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    out.push_str(&format!(
        "<testsuites name=\"oj-test\" tests=\"{}\" failures=\"{}\" errors=\"0\" time=\"{}\">\n",
        s.total, s.failed, time
    ));
    for (name, cases) in &suites {
        let fails = cases.iter().filter(|c| !c.ok).count();
        out.push_str(&format!(
            "  <testsuite name=\"{}\" tests=\"{}\" failures=\"{}\" time=\"{}\">\n",
            escape_xml(name),
            cases.len(),
            fails,
            time
        ));
        for c in cases {
            out.push_str(&format!(
                "    <testcase name=\"{}\" classname=\"{}\">\n",
                escape_xml(&c.name),
                escape_xml(name)
            ));
            if !c.ok {
                let msg = c.error.as_deref().unwrap_or("(failed)");
                out.push_str(&format!(
                    "      <failure message=\"{}\">{}</failure>\n",
                    escape_xml(msg.lines().next().unwrap_or(msg)),
                    escape_xml(msg)
                ));
            }
            out.push_str("    </testcase>\n");
        }
        out.push_str("  </testsuite>\n");
    }
    out.push_str("</testsuites>\n");
    out
}

/// 最小 XML 转义（& < > " '）。
fn escape_xml(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&apos;"),
            _ => o.push(c),
        }
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 夹具：按 (suite, name, ok, error) 造 TestSummary（业务视角：给定一组用例结果）。
    fn fx(rows: &[(&str, &str, bool, Option<&str>)]) -> TestSummary {
        let mut s = TestSummary::default();
        for (suite, name, ok, err) in rows {
            s.total += 1;
            if *ok {
                s.passed += 1;
            } else {
                s.failed += 1;
            }
            s.tests.push(TestResult {
                suite: if suite.is_empty() {
                    None
                } else {
                    Some((*suite).into())
                },
                name: (*name).into(),
                ok: *ok,
                error: err.map(|e| e.to_string()),
            });
        }
        s
    }

    #[test]
    fn given_nested_test_files_when_collect_then_recursive_and_private_dirs_skipped() {
        // 递归收集（曾只扫首层，子目录用例静默丢失）；`_` 前缀目录跳过（私有/共享代码）。
        let d = std::env::temp_dir().join(format!("oj-testcmd-collect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("nested/deeper")).unwrap();
        std::fs::create_dir_all(d.join("_shared")).unwrap();
        std::fs::write(d.join("a.test.ts"), "").unwrap();
        std::fs::write(d.join("nested/b.test.ts"), "").unwrap();
        std::fs::write(d.join("nested/deeper/c.test.ts"), "").unwrap();
        std::fs::write(d.join("nested/helper.ts"), "").unwrap();
        std::fs::write(d.join("_shared/z.test.ts"), "").unwrap();
        let mut out = Vec::new();
        collect_test_files(&d, &mut out).unwrap();
        out.sort();
        let names: Vec<_> = out
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(
            names,
            vec!["a.test.ts", "b.test.ts", "c.test.ts"],
            "{out:?}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn given_pass_and_fail_cases_when_tap_then_numbered_ok_not_ok_with_yaml_diag() {
        // TAP 13 消费方（CI 解析器）契约：1..N 编号、ok/not ok、失败附 YAML 诊断块。
        let s = fx(&[
            ("auth", "login ok", true, None),
            ("", "boom", false, Some("expect: 1 == 2")),
        ]);
        let out = to_tap(&s);
        assert!(out.starts_with("TAP version 13\n1..2\n"), "{out}");
        assert!(out.contains("ok 1 - auth > login ok\n"), "{out}");
        assert!(out.contains("not ok 2 - boom\n"), "{out}");
        assert!(out.contains("  error: |\n    expect: 1 == 2\n"), "{out}");
        assert!(out.ends_with("  ...\n"), "{out}");
    }

    #[test]
    fn given_case_without_suite_when_tap_then_bare_name_no_prefix() {
        let out = to_tap(&fx(&[("", "bare", true, None)]));
        assert!(out.contains("ok 1 - bare\n"), "{out}");
    }

    #[test]
    fn given_multisuite_with_specials_when_junit_then_grouped_escaped_failure_element() {
        // JUnit 消费方契约：按 suite 聚合 testsuite、失败数、XML 转义、failure 消息。
        let s = fx(&[
            ("a<b", "case & 1", true, None),
            ("a<b", "bad \"case\"", false, Some("line1\nline2")),
        ]);
        let out = to_junit(&s, std::time::Duration::from_millis(1500));
        assert!(out.starts_with("<?xml"), "{out}");
        assert!(
            out.contains("<testsuites name=\"oj-test\" tests=\"2\" failures=\"1\""),
            "{out}"
        );
        assert!(
            out.contains("<testsuite name=\"a&lt;b\" tests=\"2\" failures=\"1\""),
            "{out}"
        );
        assert!(out.contains("<testcase name=\"case &amp; 1\""), "{out}");
        assert!(
            out.contains("<failure message=\"line1\">line1\nline2</failure>"),
            "{out}"
        );
    }

    #[test]
    fn given_xml_specials_when_escape_then_five_entities() {
        assert_eq!(escape_xml("&<>'\""), "&amp;&lt;&gt;&apos;&quot;");
        assert_eq!(escape_xml("plain"), "plain");
    }

    #[test]
    fn given_machine_format_with_output_path_when_emit_then_report_written_to_file() {
        // CI 收口形态：--format json --output 落盘，解析器读文件而非 stdout。
        let dir = std::env::temp_dir().join(format!("oj-testcmd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("report.json");
        emit_report(
            "json",
            Some(p.to_str().unwrap()),
            &fx(&[("s", "t", true, None)]),
            1,
            std::time::Duration::from_millis(1),
        );
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["total"], 1);
        assert_eq!(v["passed"], 1);
        assert_eq!(v["failed"], 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn given_tap_without_output_when_emit_then_stdout_branch_taken() {
        // 内容正确性由 to_tap 用例钉死；此处钉「无 output → 打 stdout 不落盘」。
        emit_report(
            "tap",
            None,
            &fx(&[("s", "t", true, None)]),
            1,
            std::time::Duration::from_millis(1),
        );
    }

    #[test]
    fn given_human_format_with_failure_when_emit_then_readable_summary_printed() {
        emit_report(
            "human",
            None,
            &fx(&[("s", "t", true, None), ("s", "f", false, Some("e\nline2"))]),
            2,
            std::time::Duration::from_millis(1),
        );
    }

    #[test]
    fn given_unknown_format_when_emit_then_falls_back_to_human() {
        // 格式串打错不应 panic：_ 臂回落 human 摘要。
        emit_report(
            "nope",
            None,
            &fx(&[("s", "t", true, None)]),
            1,
            std::time::Duration::from_millis(1),
        );
    }
}
