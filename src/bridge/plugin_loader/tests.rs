//! plugin_loader 测试：四级路径解析 / 清单模式失败分类 / 扫描模式。
//! 依赖夹具插件 oj-plugin-test-mini（tests/plugins/mini，cdylib），首次测试时编译。

use super::*;
use std::sync::{Mutex, OnceLock};

/// env 相关测试串行化（同进程并行测试会互踩环境变量）。
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// 编译夹具插件（debug profile）并把产物拷入 target/<subdir>/<triple>/<short_name> 库文件，
/// 返回该目录。全进程每夹具只做一次；拷贝幂等（dest 不旧于 src 则跳过——Windows 上
/// 已加载的 dll 不可覆写，并行测试/子进程场景重拷会撞 sharing violation，code 32）。
fn fixture_plugin_dir(pkg: &str, artifact: &str, short_name: &str, subdir: &str) -> PathBuf {
    let root = ffi::workspace_root();
    let status = std::process::Command::new("cargo")
        .args(["build", "-p", pkg])
        .current_dir(&root)
        .status()
        .expect("invoke cargo build for test plugin");
    assert!(status.success(), "test plugin build failed: {pkg}");
    let (prefix, ext) = if cfg!(target_os = "windows") {
        ("", "dll")
    } else if cfg!(target_os = "macos") {
        ("lib", "dylib")
    } else {
        ("lib", "so")
    };
    let built = root
        .join("target/debug")
        .join(format!("{prefix}{artifact}.{ext}"));
    let dir = root.join("target").join(subdir).join(ffi::triple());
    std::fs::create_dir_all(&dir).unwrap();
    let dst = dir.join(ffi::plugin_file_name(short_name));
    let dst_modified = std::fs::metadata(&dst).and_then(|m| m.modified());
    let src_modified = std::fs::metadata(&built).and_then(|m| m.modified());
    let outdated = match (dst_modified, src_modified) {
        (Ok(d), Ok(s)) => d < s,
        _ => true,
    };
    if outdated {
        std::fs::copy(&built, &dst).expect("copy test plugin artifact");
    }
    dir
}

fn mini_plugin_dir() -> PathBuf {
    static ONCE: OnceLock<PathBuf> = OnceLock::new();
    ONCE.get_or_init(|| {
        fixture_plugin_dir(
            "oj-plugin-test-mini",
            "oj_plugin_test_mini",
            "mini",
            "test-plugins",
        )
    })
    .clone()
}

/// mini-kv（单轴 kv 夹具）。与 mini 分目录存放：共享目录会让 scan_loads_mini 的
/// 「目录内恰一个插件」计数断言翻倍。
fn mini_kv_plugin_dir() -> PathBuf {
    static ONCE: OnceLock<PathBuf> = OnceLock::new();
    ONCE.get_or_init(|| {
        fixture_plugin_dir(
            "oj-plugin-test-mini-kv",
            "oj_plugin_test_mini_kv",
            "mini-kv",
            "test-plugins-kv",
        )
    })
    .clone()
}

fn no_cfg(_: &str, _: Option<&str>) -> String {
    "{}".to_string()
}

/// mini-mq（单轴 mq 夹具；与 mini/mini-kv 各占独立目录，避免 scan 计数断言翻倍）。
fn mini_mq_plugin_dir() -> PathBuf {
    static ONCE: OnceLock<PathBuf> = OnceLock::new();
    ONCE.get_or_init(|| {
        fixture_plugin_dir(
            "oj-plugin-test-mini-mq",
            "oj_plugin_test_mini_mq",
            "mini-mq",
            "test-plugins-mq",
        )
    })
    .clone()
}

/// mini-mail（单轴 mail 夹具；与 mini/mini-kv/mini-mq 各占独立目录，避免 scan 计数断言翻倍）。
fn mini_mail_plugin_dir() -> PathBuf {
    static ONCE: OnceLock<PathBuf> = OnceLock::new();
    ONCE.get_or_init(|| {
        fixture_plugin_dir(
            "oj-plugin-test-mini-mail",
            "oj_plugin_test_mini_mail",
            "mini-mail",
            "test-plugins-mail",
        )
    })
    .clone()
}

/// mini-nosym（无 oj 符号的普通 cdylib）：dlopen 成功但缺 `oj_plugin_abi_version`。
fn mini_nosym_plugin_dir() -> PathBuf {
    static ONCE: OnceLock<PathBuf> = OnceLock::new();
    ONCE.get_or_init(|| {
        fixture_plugin_dir(
            "oj-plugin-test-mini-nosym",
            "oj_plugin_test_mini_nosym",
            "mini-nosym",
            "test-plugins-nosym",
        )
    })
    .clone()
}

/// mini-legacy（旧式手写符号夹具：有 oj_plugin_axis_kv、无 oj_plugin_axes——
/// 独立目录，避免 scan 计数断言翻倍）。
fn mini_legacy_plugin_dir() -> PathBuf {
    static ONCE: OnceLock<PathBuf> = OnceLock::new();
    ONCE.get_or_init(|| {
        fixture_plugin_dir(
            "oj-plugin-test-mini-legacy",
            "oj_plugin_test_mini_legacy",
            "mini-legacy",
            "test-plugins-legacy",
        )
    })
    .clone()
}

/// mini-generic（泛型轴 greet 夹具；独立目录，避免 scan 计数断言翻倍）。
fn mini_generic_plugin_dir() -> PathBuf {
    static ONCE: OnceLock<PathBuf> = OnceLock::new();
    ONCE.get_or_init(|| {
        fixture_plugin_dir(
            "oj-plugin-test-mini-generic",
            "oj_plugin_test_mini_generic",
            "mini-generic",
            "test-plugins-generic",
        )
    })
    .clone()
}

/// mini-sheet-axis（泛型轴 sheet 夹具，docs/19 S1/S2 分发探针；独立目录同理）。
fn mini_sheet_axis_plugin_dir() -> PathBuf {
    static ONCE: OnceLock<PathBuf> = OnceLock::new();
    ONCE.get_or_init(|| {
        fixture_plugin_dir(
            "oj-plugin-test-mini-sheet-axis",
            "oj_plugin_test_mini_sheet_axis",
            "sheet-axis",
            "test-plugins-sheet-axis",
        )
    })
    .clone()
}

/// mini-sheet（单轴 sheet 夹具；与 mini/mini-kv/... 各占独立目录，避免 scan 计数断言翻倍）。
fn mini_sheet_plugin_dir() -> PathBuf {
    static ONCE: OnceLock<PathBuf> = OnceLock::new();
    ONCE.get_or_init(|| {
        fixture_plugin_dir(
            "oj-plugin-test-mini-sheet",
            "oj_plugin_test_mini_sheet",
            "mini-sheet",
            "test-plugins-sheet",
        )
    })
    .clone()
}

// ---- 路径解析 ----

#[test]
fn resolve_env_overrides_toml() {
    let _g = ENV_LOCK.lock().unwrap();
    let base = tempfile::tempdir().unwrap();
    let env_dir = base.path().join("env-plugins").join(ffi::triple());
    let toml_dir = base.path().join("toml-plugins").join(ffi::triple());
    std::fs::create_dir_all(&env_dir).unwrap();
    std::fs::create_dir_all(&toml_dir).unwrap();
    unsafe { std::env::set_var("OJ_PLUGINS_DIR", base.path().join("env-plugins")) };
    let got = resolve_plugins_dir(base.path(), Some(Path::new("toml-plugins"))).unwrap();
    assert_eq!(got, Some(env_dir));
    unsafe { std::env::remove_var("OJ_PLUGINS_DIR") };
}

#[test]
fn resolve_toml_relative_to_config_dir() {
    let _g = ENV_LOCK.lock().unwrap();
    unsafe { std::env::remove_var("OJ_PLUGINS_DIR") };
    let base = tempfile::tempdir().unwrap();
    let dir = base.path().join("my-plugins").join(ffi::triple());
    std::fs::create_dir_all(&dir).unwrap();
    let got = resolve_plugins_dir(base.path(), Some(Path::new("my-plugins"))).unwrap();
    assert_eq!(got, Some(dir));
}

#[test]
fn resolve_explicit_missing_is_err() {
    let _g = ENV_LOCK.lock().unwrap();
    unsafe { std::env::remove_var("OJ_PLUGINS_DIR") };
    let base = tempfile::tempdir().unwrap();
    let err = resolve_plugins_dir(base.path(), Some(Path::new("nope"))).unwrap_err();
    assert!(err.contains("plugins dir not found"), "{err}");
}

#[test]
fn resolve_default_missing_is_none() {
    let _g = ENV_LOCK.lock().unwrap();
    unsafe { std::env::remove_var("OJ_PLUGINS_DIR") };
    // <exe>/plugins 与 <workspace_root>/bin/plugins 均不存在时为零插件。
    // 测试进程 exe 在 target/debug/deps，workspace root 的 bin/plugins 无构件（若日后有了需改此测试）。
    let got = resolve_plugins_dir(Path::new("/nonexistent-cfg"), None).unwrap();
    if ffi::workspace_root()
        .join("bin")
        .join("plugins")
        .join(ffi::triple())
        .is_dir()
    {
        return; // 环境已有默认目录则跳过
    }
    assert_eq!(got, None);
}

#[test]
fn resolve_bundled_layout_from_oj_bundled_ld() {
    let _g = ENV_LOCK.lock().unwrap();
    unsafe { std::env::remove_var("OJ_PLUGINS_DIR") };
    // 打包形态：OJ_BUNDLED_LD 指向 <bin>/lib/ld-linux-*（启动器 exec 动态加载器的
    // 产物），真实插件目录是同 <bin> 下的 plugins/。exe 侧候选（测试进程在
    // target/.../deps）与 workspace 候选均不涉，命中全靠 bundled 候选。
    let base = tempfile::tempdir().unwrap();
    let bin_dir = base.path().join("bin");
    let ld = bin_dir.join("lib").join("ld-linux-x86-64.so.2");
    std::fs::create_dir_all(ld.parent().unwrap()).unwrap();
    std::fs::write(&ld, b"").unwrap();
    let dir = bin_dir.join("plugins").join(ffi::triple());
    std::fs::create_dir_all(&dir).unwrap();
    unsafe { std::env::set_var("OJ_BUNDLED_LD", &ld) };
    let got = resolve_plugins_dir(Path::new("/nonexistent-cfg"), None).unwrap();
    unsafe { std::env::remove_var("OJ_BUNDLED_LD") };
    assert_eq!(got, Some(dir));
}

#[test]
fn resolve_env_still_overrides_bundled_layout() {
    let _g = ENV_LOCK.lock().unwrap();
    // OJ_PLUGINS_DIR 优先级高于打包布局候选（四级解析第 1 级不变）。
    let base = tempfile::tempdir().unwrap();
    let bin_dir = base.path().join("bin");
    let ld = bin_dir.join("lib").join("ld-linux-x86-64.so.2");
    std::fs::create_dir_all(ld.parent().unwrap()).unwrap();
    std::fs::write(&ld, b"").unwrap();
    std::fs::create_dir_all(bin_dir.join("plugins").join(ffi::triple())).unwrap();
    let env_dir = base.path().join("env-plugins").join(ffi::triple());
    std::fs::create_dir_all(&env_dir).unwrap();
    unsafe {
        std::env::set_var("OJ_BUNDLED_LD", &ld);
        std::env::set_var("OJ_PLUGINS_DIR", base.path().join("env-plugins"));
    }
    let got = resolve_plugins_dir(Path::new("/nonexistent-cfg"), None).unwrap();
    unsafe {
        std::env::remove_var("OJ_BUNDLED_LD");
        std::env::remove_var("OJ_PLUGINS_DIR");
    }
    assert_eq!(got, Some(env_dir));
}

// ---- 清单模式 ----

#[test]
fn manifest_load_ok() {
    let _g = ENV_LOCK.lock().unwrap();
    let dir = mini_plugin_dir();
    let manifest = vec![PluginManifestEntry {
        name: "mini".into(),
        semver_pin: None,
    }];
    let loaded = load_manifest(&dir, &manifest, host_context(), &no_cfg).unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(&loaded[0].descriptor.name[..], "mini");
    assert_eq!(loaded[0].descriptor.abi_version, ABI_VERSION);
}

#[test]
fn manifest_file_missing() {
    let dir = mini_plugin_dir();
    let manifest = vec![PluginManifestEntry {
        name: "ghost".into(),
        semver_pin: None,
    }];
    let err = load_manifest(&dir, &manifest, host_context(), &no_cfg).unwrap_err();
    assert!(matches!(err, PluginLoadError::FileMissing { .. }), "{err}");
}

#[test]
fn manifest_abi_mismatch() {
    let _g = ENV_LOCK.lock().unwrap();
    let dir = mini_plugin_dir();
    // 夹具读宿主进程 env 伪造 descriptor.abi_version（oj_plugin_abi_version 符号仍为真值，
    // 走第二道 descriptor 门禁）。
    unsafe { std::env::set_var("MINI_FAKE_ABI", "999") };
    let manifest = vec![PluginManifestEntry {
        name: "mini".into(),
        semver_pin: None,
    }];
    let err = load_manifest(&dir, &manifest, host_context(), &no_cfg).unwrap_err();
    unsafe { std::env::remove_var("MINI_FAKE_ABI") };
    let msg = err.to_string();
    match err {
        PluginLoadError::AbiMismatch {
            plugin,
            host,
            plugin_fp,
            host_fp,
        } => {
            assert_eq!(plugin, 999);
            assert_eq!(host, ABI_VERSION);
            // 双方 fingerprint + 处置指引（重新整体拷贝 bin/，禁止增量覆盖）。
            assert!(host_fp.contains("oj-plugin-ffi"));
            assert!(msg.contains("重新整体拷贝 bin/"), "msg: {msg}");
            assert!(msg.contains("禁止增量覆盖"), "msg: {msg}");
            assert!(msg.contains(&plugin_fp), "msg: {msg}");
        }
        other => panic!("expected AbiMismatch, got {other}"),
    }
}

#[test]
fn manifest_identity_mismatch() {
    let _g = ENV_LOCK.lock().unwrap();
    // 独立临时目录摆"冒名者"，不复用共享插件目录：残留文件会污染
    // scan_loads_mini 的计数断言（shared dir 会被所有测试共享）。
    let base = mini_plugin_dir();
    let tmp = tempfile::tempdir().unwrap();
    let impostor = tmp.path().join(ffi::plugin_file_name("impostor"));
    std::fs::copy(base.join(ffi::plugin_file_name("mini")), &impostor).unwrap();
    let manifest = vec![PluginManifestEntry {
        name: "impostor".into(),
        semver_pin: None,
    }];
    let err = load_manifest(tmp.path(), &manifest, host_context(), &no_cfg).unwrap_err();
    assert!(
        matches!(err, PluginLoadError::IdentityMismatch { .. }),
        "{err}"
    );
}

#[test]
fn manifest_semver_pin_mismatch() {
    let _g = ENV_LOCK.lock().unwrap();
    let dir = mini_plugin_dir();
    let manifest = vec![PluginManifestEntry {
        name: "mini".into(),
        semver_pin: Some("9.9.9".into()),
    }];
    let err = load_manifest(&dir, &manifest, host_context(), &no_cfg).unwrap_err();
    assert!(
        matches!(err, PluginLoadError::IdentityMismatch { .. }),
        "{err}"
    );
}

/// init 期 panic → 宿主分类为 InitFailed（入口宏 catch_unwind 收敛，宿主进程不终止），
/// 错误带插件名与 panic 归因（spec §3 panic 围堵）。
#[test]
fn init_panic_is_classified_error() {
    let _g = ENV_LOCK.lock().unwrap();
    let dir = mini_plugin_dir();
    unsafe { std::env::set_var("MINI_PANIC", "1") };
    let manifest = vec![PluginManifestEntry {
        name: "mini".into(),
        semver_pin: None,
    }];
    let err = load_manifest(&dir, &manifest, host_context(), &no_cfg).unwrap_err();
    unsafe { std::env::remove_var("MINI_PANIC") };
    match err {
        PluginLoadError::InitFailed { name, detail } => {
            assert_eq!(name, "mini");
            assert!(detail.contains("panic"), "{detail}");
        }
        other => panic!("expected InitFailed, got {other}"),
    }
}

/// 宿主 panic hook 归因（spec §3）：宿主在 `CURRENT_PLUGIN` 置位窗口内 panic（此处
/// 为 load_one 的 cfg_for 参数求值期）→ hook 输出 `[oj-plugin] panic while loading
/// plugin '<name>' (host fingerprint: …)` 后透传。init 期插件侧 panic 由入口宏
/// catch_unwind 收敛（见 init_panic_is_classified_error），hook 管的是宿主可见的 panic。
/// 以子进程核对 stderr 归因行（同进程 eprintln 会被测试捕获吞掉）。
#[test]
fn panic_hook_attribution_line_emitted() {
    let exe = std::env::current_exe().unwrap();
    let out = std::process::Command::new(exe)
        .arg("panic_hook_emit_helper")
        .arg("--nocapture") // 直跑测试二进制：不过 --nocapture 则 libtest 吞掉通过测试的 stderr
        // 父进程并行 env 测试可能已 set 这些变量，子进程不得继承（否则 mini 插件
        // 行为改变，cfg_for panic 路径走不到，归因行缺失）。
        .env_remove("MINI_FAKE_ABI")
        .env_remove("MINI_PANIC")
        .output()
        .expect("run helper subprocess");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("[oj-plugin] panic while loading plugin 'mini'"),
        "attribution line missing in subprocess stderr:\n{stderr}"
    );
    assert!(
        stderr.contains(oj_plugin_ffi::HOST_FINGERPRINT),
        "host fingerprint missing in attribution:\n{stderr}"
    );
}

/// helper：宿主 cfg_for 内 panic（CURRENT_PLUGIN=Some("mini") 窗口），经 hook 打印
/// 归因后传播；catch_unwind 兜住，进程不终止。
#[test]
fn panic_hook_emit_helper() {
    let _g = ENV_LOCK.lock().unwrap();
    let dir = mini_plugin_dir();
    let manifest = vec![PluginManifestEntry {
        name: "mini".into(),
        semver_pin: None,
    }];
    let r = std::panic::catch_unwind(|| {
        let _ = load_manifest(&dir, &manifest, host_context(), &|_, _| panic!("cfg boom"));
    });
    assert!(r.is_err(), "host panic must propagate (not swallowed)");
}

#[test]
fn manifest_semver_pin_ok() {
    let _g = ENV_LOCK.lock().unwrap();
    let dir = mini_plugin_dir();
    let manifest = vec![PluginManifestEntry {
        name: "mini".into(),
        semver_pin: Some("0.1.0".into()),
    }];
    assert!(load_manifest(&dir, &manifest, host_context(), &no_cfg).is_ok());
}

// ---- 扫描模式 ----

#[test]
fn scan_empty_dir_is_zero_plugins() {
    let base = tempfile::tempdir().unwrap();
    let loaded = load_scanned(base.path(), host_context(), &|_, _| "{}".to_string()).unwrap();
    assert!(loaded.is_empty());
}

#[test]
fn scan_missing_dir_is_zero_plugins() {
    let loaded = load_scanned(
        Path::new("/nonexistent-plugins-dir"),
        host_context(),
        &|_, _| "{}".to_string(),
    )
    .unwrap();
    assert!(loaded.is_empty());
}

#[test]
fn scan_loads_mini() {
    let _g = ENV_LOCK.lock().unwrap();
    let dir = mini_plugin_dir();
    let loaded = load_scanned(&dir, host_context(), &|_, _| "{}".to_string()).unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(&loaded[0].descriptor.name[..], "mini");
}

// ---- 按轴探测（dlsym）----

/// mini（零轴）：加载成功但所有轴 None；mini-kv（单轴）：kv 有、auth 无。
#[test]
fn probe_finds_declared_axis_and_misses_undeclared() {
    let _g = ENV_LOCK.lock().unwrap();
    unsafe { std::env::remove_var("MINI_FAKE_ABI") };
    unsafe { std::env::remove_var("MINI_PANIC") };
    let mini = super::load_one(
        &mini_plugin_dir().join(ffi::plugin_file_name("mini")),
        None,
        host_context(),
        &no_cfg,
    )
    .unwrap();
    assert!(mini.registrations.kv.is_none());
    let mkv = super::load_one(
        &mini_kv_plugin_dir().join(ffi::plugin_file_name("mini-kv")),
        None,
        host_context(),
        &no_cfg,
    )
    .unwrap();
    assert!(mkv.registrations.kv.is_some());
    assert!(mkv.registrations.auth.is_none());
}

/// mini（零轴）：mq 槽 None；mini-mq（单轴 mq）：mq 槽 Some——加轴零破坏回归（ABI 7 不变）。
#[test]
fn probe_finds_mq_axis_and_zero_axis_mini_misses_it() {
    let _g = ENV_LOCK.lock().unwrap();
    unsafe { std::env::remove_var("MINI_FAKE_ABI") };
    unsafe { std::env::remove_var("MINI_PANIC") };
    let mini = super::load_one(
        &mini_plugin_dir().join(ffi::plugin_file_name("mini")),
        None,
        host_context(),
        &no_cfg,
    )
    .unwrap();
    assert!(mini.registrations.mq.is_none());
    let mmq = super::load_one(
        &mini_mq_plugin_dir().join(ffi::plugin_file_name("mini-mq")),
        None,
        host_context(),
        &no_cfg,
    )
    .unwrap();
    assert!(mmq.registrations.mq.is_some());
    assert_eq!(mmq.descriptor.abi_version, oj_plugin_ffi::ABI_VERSION);
}

/// mini（零轴）：mail 槽 None；mini-mail（单轴 mail）：mail 槽 Some——加轴零破坏回归
/// （ABI 保持 8）。本用例是 `probe_axes` 的 `"mail"` 臂**唯一的行为级覆盖**：真装载一个
/// 导出 `oj_plugin_axis_mail` 的 cdylib，走 dlsym → 转型 → 填槽全链路（臂写错类型即滥用
/// 未定义转型，字段/符号配对本用例也一并钉住）。
#[test]
fn probe_finds_mail_axis_and_zero_axis_mini_misses_it() {
    let _g = ENV_LOCK.lock().unwrap();
    unsafe { std::env::remove_var("MINI_FAKE_ABI") };
    unsafe { std::env::remove_var("MINI_PANIC") };
    let mini = super::load_one(
        &mini_plugin_dir().join(ffi::plugin_file_name("mini")),
        None,
        host_context(),
        &no_cfg,
    )
    .unwrap();
    assert!(mini.registrations.mail.is_none());
    let mmail = super::load_one(
        &mini_mail_plugin_dir().join(ffi::plugin_file_name("mini-mail")),
        None,
        host_context(),
        &no_cfg,
    )
    .unwrap();
    assert!(mmail.registrations.mail.is_some());
    assert_eq!(mmail.descriptor.abi_version, oj_plugin_ffi::ABI_VERSION);
}

/// sheet 第 10 轴回归钉（P1.5，spec §5.8）：TYPED_AXES 含 sheet + provides("sheet")
/// 非 None——四处同步漏改即红（provides 兜底注释点名的跨 crate 漂移回归）。
#[test]
fn sheet_axis_in_typed_axes_and_provides() {
    assert!(TYPED_AXES.contains(&"sheet"), "sheet 未进 TYPED_AXES");
    let r = Registrations::default();
    assert_eq!(r.provides("sheet"), Some(false), "sheet 缺 provides 分支");
}

/// sheet 第 10 轴行为级覆盖（同 mail 先例）：真装载导出 `oj_plugin_axis_sheet` 的
/// cdylib，走自报清单 → classify_axes typed 臂 → fill_typed_slot("sheet") 全链路
///（臂写错类型即滥用未定义转型，本用例一并钉住）；零轴 mini 的 sheet 槽保持 None。
#[test]
fn probe_finds_sheet_axis_and_zero_axis_mini_misses_it() {
    let _g = ENV_LOCK.lock().unwrap();
    clear_mini_hooks();
    let mini = super::load_one(
        &mini_plugin_dir().join(ffi::plugin_file_name("mini")),
        None,
        host_context(),
        &no_cfg,
    )
    .unwrap();
    assert!(mini.registrations.sheet.is_none());
    let msheet = super::load_one(
        &mini_sheet_plugin_dir().join(ffi::plugin_file_name("mini-sheet")),
        None,
        host_context(),
        &no_cfg,
    )
    .unwrap();
    assert!(msheet.registrations.sheet.is_some());
    assert_eq!(msheet.descriptor.abi_version, oj_plugin_ffi::ABI_VERSION);
}

/// `Registrations::provides` 的 one-hot 守护：只把 mail 槽置 `Some`，`provides` 必须
/// **仅**对 "mail" 为 true。能捕获 `"mail" => self.mq.is_some()` 这类复制粘贴错
/// （轴名与槽位错配）——那种错在 `probe_axes` 里是 UB 转型、在纯 is_some 断言下无从察觉。
/// 哨兵 `submit` 体 `unreachable!()`：`provides` 只做 `is_some()`，不会调用方法。
#[test]
fn given_only_mail_slot_set_when_provides_then_only_mail_is_true() {
    extern "C" fn submit(
        _: oj_plugin_ffi::RString,
        _: oj_plugin_ffi::RString,
        _: oj_plugin_ffi::RVec<oj_plugin_ffi::MailAttachment>,
    ) -> oj_plugin_ffi::FfiFuture {
        unreachable!("provides 只做 is_some()，不调用 vtable 方法")
    }
    static MAIL_VT: oj_plugin_ffi::MailVtable = oj_plugin_ffi::MailVtable { submit };

    // mail 必须在 TYPED_AXES 里，否则下面的循环覆盖不到它（本断言非恒真）。
    assert!(TYPED_AXES.contains(&"mail"));
    let r = Registrations {
        mail: Some(&MAIL_VT),
        ..Default::default()
    };
    for a in TYPED_AXES {
        assert_eq!(r.provides(a), Some(*a == "mail"), "axis {a} 判定错配");
    }
}

/// `TYPED_AXES` 每项都必须有 `provides` 分支（加轴漏改 → 本测试红，而不是等到
/// `cargo xtask plugin <name> --check` 才发现）。未知轴须返回 `None`（而非 panic），
/// `check()` 据此给普通 Err。
#[test]
fn given_axes_table_when_provides_then_every_axis_has_a_branch() {
    let r = Registrations::default();
    for a in TYPED_AXES {
        assert!(r.provides(a).is_some(), "axis {a} 缺 provides 分支");
    }
    assert_eq!(r.provides("no-such-axis"), None);
}

/// mini-mq call echo 契约冒烟：method + payload 原样回显（JSON in → JSON out）。
#[tokio::test]
async fn given_mini_mq_when_call_echo_then_method_and_payload_roundtrip() {
    // ENV_LOCK 只护同步的 load_one（读 env 在装载期）；guard 须在 await 前释放
    // （clippy await_holding_lock）。
    let vt = {
        let _g = ENV_LOCK.lock().unwrap();
        unsafe { std::env::remove_var("MINI_FAKE_ABI") };
        unsafe { std::env::remove_var("MINI_PANIC") };
        let mmq = super::load_one(
            &mini_mq_plugin_dir().join(ffi::plugin_file_name("mini-mq")),
            None,
            host_context(),
            &no_cfg,
        )
        .unwrap();
        mmq.registrations.mq.unwrap()
    };
    let connected = crate::bridge::ffi::await_ffi((vt.connect)(RString::from("{}")))
        .await
        .unwrap();
    assert_eq!(String::from_utf8(connected).unwrap(), r#"{"handle":1}"#);
    let out = crate::bridge::ffi::await_ffi((vt.call)(
        1,
        RString::from("echo"),
        RString::from(r#"{"a":1}"#),
    ))
    .await
    .unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        r#"{"method":"echo","payload":{"a":1}}"#
    );
}

#[test]
fn scan_bad_plugin_is_err_not_skipped() {
    let base = tempfile::tempdir().unwrap();
    let bad = base.path().join(ffi::plugin_file_name("bad"));
    std::fs::write(&bad, b"not a real shared library").unwrap();
    let err = load_scanned(base.path(), host_context(), &|_, _| "{}".to_string()).unwrap_err();
    // loader 拒绝（分类为 PlatformMismatch 或 DependencyResolution 均可，关键是不静默跳过）。
    assert!(
        matches!(
            err,
            PluginLoadError::PlatformMismatch { .. } | PluginLoadError::DependencyResolution { .. }
        ),
        "{err}"
    );
}

// ---- 自省 / 其余失败分类补测 ----

/// 清掉 mini 行为开关（并行测试可能已 set，防互踩）。
fn clear_mini_hooks() {
    unsafe { std::env::remove_var("MINI_FAKE_ABI") };
    unsafe { std::env::remove_var("MINI_PANIC") };
    unsafe { std::env::remove_var("MINI_FAKE_FINGERPRINT") };
}

/// Debug 自省形态（运维诊断用）：须点名插件名 / semver / abi_version。
#[test]
fn given_loaded_plugin_when_debug_format_then_names_plugin_semver_and_abi() {
    let _g = ENV_LOCK.lock().unwrap();
    clear_mini_hooks();
    let loaded = super::load_one(
        &mini_plugin_dir().join(ffi::plugin_file_name("mini")),
        None,
        host_context(),
        &no_cfg,
    )
    .unwrap();
    let dbg = format!("{loaded:?}");
    assert!(dbg.contains("LoadedPlugin"), "{dbg}");
    assert!(dbg.contains("mini"), "{dbg}");
    assert!(dbg.contains("0.1.0"), "{dbg}");
    assert!(dbg.contains("abi_version"), "{dbg}");
}

/// dlopen 成功但缺 ABI 符号（无 oj 符号的普通 cdylib）→ SymbolMissing 且点名符号；
/// 这是不走入口宏的手写库的第一道门禁（spec §4 失败分类之三）。
#[test]
fn given_library_without_abi_symbol_when_load_then_symbol_missing() {
    let dir = mini_nosym_plugin_dir();
    let err = super::load_one(
        &dir.join(ffi::plugin_file_name("mini-nosym")),
        None,
        host_context(),
        &no_cfg,
    )
    .unwrap_err();
    match err {
        PluginLoadError::SymbolMissing { symbol, .. } => {
            assert_eq!(symbol, "oj_plugin_abi_version");
        }
        other => panic!("expected SymbolMissing, got {other}"),
    }
}

/// 指纹不符仅告警不 fail（spec §3）：夹具经 MINI_FAKE_FINGERPRINT 伪造指纹，
/// 加载须成功且 descriptor 原样保留（宿主自报的指纹进 PluginInfo 供运维核对）。
#[test]
fn given_fingerprint_mismatch_when_load_then_warn_only_and_still_ok() {
    let _g = ENV_LOCK.lock().unwrap();
    clear_mini_hooks();
    let dir = mini_plugin_dir();
    unsafe { std::env::set_var("MINI_FAKE_FINGERPRINT", "rustc-999-bogus") };
    let loaded = super::load_one(
        &dir.join(ffi::plugin_file_name("mini")),
        None,
        host_context(),
        &no_cfg,
    );
    unsafe { std::env::remove_var("MINI_FAKE_FINGERPRINT") };
    let loaded = loaded.unwrap();
    assert_eq!(&loaded.descriptor.name[..], "mini");
    assert_eq!(&loaded.descriptor.fingerprint[..], "rustc-999-bogus");
}

// ---- 轴自报清单：旧插件回退 / 泛型轴（T2 红测，T3 转绿）----

/// 旧式插件（无 oj_plugin_axes 自报符号）→ 宿主回退逐轴 dlsym，kv 槽仍被填上。
#[test]
fn legacy_plugin_without_axes_symbol_loads_via_fallback() {
    let _g = ENV_LOCK.lock().unwrap();
    clear_mini_hooks();
    let dir = mini_legacy_plugin_dir();
    let loaded = load_scanned(&dir, host_context(), &no_cfg).expect("legacy scan load");
    assert_eq!(loaded.len(), 1);
    assert!(
        loaded[0].registrations.kv.is_some(),
        "kv via fallback dlsym"
    );
}

/// 泛型轴插件：greet 经自报清单进 generic_axes；不在 10 个类型化轴内 → kv 槽 None。
#[test]
fn generic_axis_plugin_reports_greet_axis() {
    let _g = ENV_LOCK.lock().unwrap();
    clear_mini_hooks();
    let dir = mini_generic_plugin_dir();
    let loaded = load_scanned(&dir, host_context(), &no_cfg).expect("generic scan load");
    assert_eq!(loaded.len(), 1);
    let names: Vec<&str> = loaded[0]
        .generic_axes
        .iter()
        .map(|(n, _)| n.as_str())
        .collect();
    assert_eq!(names, vec!["greet"]);
    assert!(loaded[0].registrations.kv.is_none());
}

/// mini-sheet-axis（docs/19 S1/S2）：generic 声明 `sheet` 自 v0.1.156 起可载
/// （v0.1.152 的保留名拒载已解除——分发管道落泛型轴通道），typed sheet 槽保持 None。
#[test]
fn generic_sheet_axis_plugin_reports_sheet_axis() {
    let _g = ENV_LOCK.lock().unwrap();
    clear_mini_hooks();
    let dir = mini_sheet_axis_plugin_dir();
    let loaded = load_scanned(&dir, host_context(), &no_cfg).expect("sheet-axis scan load");
    assert_eq!(loaded.len(), 1);
    let names: Vec<&str> = loaded[0]
        .generic_axes
        .iter()
        .map(|(n, _)| n.as_str())
        .collect();
    assert_eq!(names, vec!["sheet"]);
    assert!(loaded[0].registrations.sheet.is_none());
}

/// mini-sheet-axis 分发契约（真实 dylib vtable 过 call_axis）：信封形 / unknown_op /
/// payload_too_large / 会话簿记（open→read_range→close，docs/19 §3.2 + §3.4）。
#[tokio::test(flavor = "current_thread")]
async fn mini_sheet_axis_dispatch_contract() {
    use super::super::generic_axis::call_axis;
    // ENV_LOCK 只护同步装载段（guard 跨 await 会触 clippy::await-holding-lock）。
    let vt = {
        let _g = ENV_LOCK.lock().unwrap();
        clear_mini_hooks();
        let dir = mini_sheet_axis_plugin_dir();
        let loaded = load_scanned(&dir, host_context(), &no_cfg).expect("sheet-axis scan load");
        loaded[0].generic_axes[0].1
    };

    // unknown op → unknown_op 信封（fail-fast，REQ-S1）。
    let env = call_axis(vt, "nope", "{}").await.unwrap();
    assert_eq!(env["ok"], false, "{env}");
    assert_eq!(env["error"]["code"], "unknown_op", "{env}");
    // 词表内未实现 → invalid_request（明示夹具面）。
    let env = call_axis(vt, "save_archive", "{}").await.unwrap();
    assert_eq!(env["error"]["code"], "invalid_request", "{env}");
    // 内联保真腿：find_cells query 逐字回声（REQ-S2 inline leg）。
    let env = call_axis(vt, "find_cells", r#"{"query":"aé中"}"#)
        .await
        .unwrap();
    assert_eq!(env["ok"], true, "{env}");
    assert_eq!(env["result"]["query"], "aé中", "{env}");
    // 会话簿记：open 发 sessionId；未知 sessionId 读面 invalid_request；close 释放。
    let env = call_axis(vt, "open", "{}").await.unwrap();
    let session = env["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_string();
    let env = call_axis(vt, "read_range", &format!(r#"{{"sessionId":"{session}"}}"#))
        .await
        .unwrap();
    assert_eq!(env["ok"], true, "{env}");
    let env = call_axis(vt, "read_range", r#"{"sessionId":"ghost"}"#)
        .await
        .unwrap();
    assert_eq!(env["error"]["code"], "invalid_request", "{env}");
    let env = call_axis(vt, "close", &format!(r#"{{"sessionId":"{session}"}}"#))
        .await
        .unwrap();
    assert_eq!(env["ok"], true, "{env}");
    // >256KiB args → payload_too_large（REQ-S2 cap leg）。
    let big = format!("{{\"query\":\"{}\"}}", "x".repeat(256 * 1024 + 1));
    let env = call_axis(vt, "find_cells", &big).await.unwrap();
    assert_eq!(env["error"]["code"], "payload_too_large", "{env}");
    // cancel 信封透传（S3 前置面）。
    let env = call_axis(vt, "cancel", r#"{"targetRequestId":"req-1"}"#)
        .await
        .unwrap();
    assert_eq!(env["result"]["cancelled"], "req-1", "{env}");
}

/// TYPED-kind 自报未知轴名（不在 TYPED_AXES）→ 告警后忽略（v0.1.58 起
/// unknown_axes 字段已移除——泛型轴通道承接一切合法新轴，typed 未知名是
/// 插件/宿主版本错配，告警即终点），所有类型化槽保持 None——classify_axes
/// 按 kind 路由，不再按名猜测通道（oj-ldap 迁移场景：自报 ldap + GenericVtable
/// 走 GENERIC 臂才不会被误 cast）。
#[test]
fn typed_kind_unknown_axis_name_is_warned_and_ignored_with_no_slots() {
    extern "C" fn stub_call(_op: RString, _args: RString) -> FfiFuture {
        unreachable!("classify 只收指针，不调用 vtable 方法")
    }
    static VT: oj_plugin_ffi::GenericVtable = oj_plugin_ffi::GenericVtable { call: stub_call };
    let decls = [oj_plugin_ffi::AxisDecl {
        name: RString::from("greet"),
        vtable: &VT as *const _ as *const std::ffi::c_void,
        kind: oj_plugin_ffi::AXIS_KIND_TYPED,
    }];
    let (r, generic) = classify_axes("test-plugin", decls.iter());
    assert!(generic.is_empty());
    for a in TYPED_AXES {
        assert_eq!(r.provides(a), Some(false), "轴 {a} 槽被误填");
    }
}

// ---- 装配期 connect 适配（kv_backend_connect / blob_backend_connect）----

use oj_plugin_ffi::{BlobBackendVtable, FfiFuture, KVStoreVtable};

/// 断言 connect 为 Err 并取错误文案（Ok 型是非 Debug 的 Arc<dyn KVStore/BlobBackend>）。
fn connect_err<T: ?Sized>(r: Result<Arc<T>, String>) -> String {
    match r {
        Ok(_) => panic!("expected connect failure"),
        Err(e) => e,
    }
}

/// kv 连接假 vtable：0=ok {"handle":9}；1=插件报错；2=非 JSON；3=缺 handle。
static PL_KV_MODE: Mutex<u8> = Mutex::new(0);
static PL_KV_GOT_CFG: Mutex<String> = Mutex::new(String::new());

extern "C" fn pl_kv_connect(cfg: RString) -> FfiFuture {
    *PL_KV_GOT_CFG.lock().unwrap() = cfg[..].to_string();
    match *PL_KV_MODE.lock().unwrap() {
        1 => oj_plugin_ffi::ready_err("kv down"),
        2 => oj_plugin_ffi::ready_ok(b"gibberish".to_vec()),
        3 => oj_plugin_ffi::ready_ok(br#"{}"#.to_vec()),
        _ => oj_plugin_ffi::ready_ok(br#"{"handle":9}"#.to_vec()),
    }
}
extern "C" fn pl_kv_stub_get(_h: u64, _k: RString) -> FfiFuture {
    oj_plugin_ffi::ready_err("stub")
}
extern "C" fn pl_kv_stub_set(_h: u64, _k: RString, _v: RString) -> FfiFuture {
    oj_plugin_ffi::ready_err("stub")
}
extern "C" fn pl_kv_stub_expire(_h: u64, _k: RString, _t: u64) -> FfiFuture {
    oj_plugin_ffi::ready_err("stub")
}
extern "C" fn pl_kv_stub_cas(
    _h: u64,
    _k: RString,
    _e: oj_plugin_ffi::ROption<RString>,
    _v: oj_plugin_ffi::ROption<RString>,
    _t: u64,
) -> FfiFuture {
    oj_plugin_ffi::ready_err("stub")
}
extern "C" fn pl_kv_stub_setnx(_h: u64, _k: RString, _v: RString, _t: u64) -> FfiFuture {
    oj_plugin_ffi::ready_err("stub")
}
extern "C" fn pl_kv_stub_get_set(_h: u64, _k: RString, _v: RString, _t: u64) -> FfiFuture {
    oj_plugin_ffi::ready_err("stub")
}
extern "C" fn pl_kv_close(_h: u64) {}

static PL_KV_VT: KVStoreVtable = KVStoreVtable {
    connect: pl_kv_connect,
    get: pl_kv_stub_get,
    set: pl_kv_stub_set,
    del: pl_kv_stub_get,
    expire: pl_kv_stub_expire,
    incr: pl_kv_stub_get,
    cas: pl_kv_stub_cas,
    setnx: pl_kv_stub_setnx,
    get_set: pl_kv_stub_get_set,
    close: pl_kv_close,
};

/// kv 装配期 connect 成功 + 三类失败（插件报错 / 非 JSON / 缺 handle）——
/// 合为一个用例串行驱动：模式开关是进程级 static，并行用例会在 await 点互踩。
#[tokio::test]
async fn given_kv_vtable_when_backend_connect_then_cfg_forwarded_and_errs_name_the_stage() {
    // 成功路径：url 以 `{"url":...}` JSON 过线，handle 提取成 FfiKVStore。
    *PL_KV_MODE.lock().unwrap() = 0;
    let store = kv_backend_connect(&PL_KV_VT, "redis://h:6379")
        .await
        .unwrap();
    assert_eq!(
        PL_KV_GOT_CFG.lock().unwrap().as_str(),
        r#"{"url":"redis://h:6379"}"#
    );
    // store 是 core KVStore 形态（handle 已包进适配器；方法错误臂由假 vtable 兜底）。
    assert!(store.get("k").await.is_err());
    // 失败臂：各自错误文案点名阶段（spec §3 错误透传契约）。
    *PL_KV_MODE.lock().unwrap() = 1;
    let e = connect_err(kv_backend_connect(&PL_KV_VT, "redis://h").await);
    assert!(e.contains("kv connect") && e.contains("kv down"), "{e}");
    *PL_KV_MODE.lock().unwrap() = 2;
    let e = connect_err(kv_backend_connect(&PL_KV_VT, "redis://h").await);
    assert!(e.contains("kv connect decode"), "{e}");
    *PL_KV_MODE.lock().unwrap() = 3;
    let e = connect_err(kv_backend_connect(&PL_KV_VT, "redis://h").await);
    assert!(e.contains("kv connect: missing handle"), "{e}");
    *PL_KV_MODE.lock().unwrap() = 0;
}

/// blob 连接假 vtable：0=ok {"handle":8}；1=插件报错；2=非 JSON；3=缺 handle。
static PL_BLOB_MODE: Mutex<u8> = Mutex::new(0);
static PL_BLOB_GOT: Mutex<(String, String)> = Mutex::new((String::new(), String::new()));

extern "C" fn pl_blob_connect(name: RString, cfg: RString) -> FfiFuture {
    *PL_BLOB_GOT.lock().unwrap() = (name[..].to_string(), cfg[..].to_string());
    match *PL_BLOB_MODE.lock().unwrap() {
        1 => oj_plugin_ffi::ready_err("s3 down"),
        2 => oj_plugin_ffi::ready_ok(b"gibberish".to_vec()),
        3 => oj_plugin_ffi::ready_ok(br#"{}"#.to_vec()),
        _ => oj_plugin_ffi::ready_ok(br#"{"handle":8}"#.to_vec()),
    }
}
extern "C" fn pl_blob_stub(_h: u64, _k: RString) -> FfiFuture {
    oj_plugin_ffi::ready_err("stub")
}
extern "C" fn pl_blob_upload_url(_h: u64, _k: RString, _op: RString) -> FfiFuture {
    oj_plugin_ffi::ready_err("stub")
}
extern "C" fn pl_blob_put(
    _h: u64,
    _k: RString,
    _b: oj_plugin_ffi::RBytes,
    _ct: RString,
) -> FfiFuture {
    oj_plugin_ffi::ready_err("stub")
}
extern "C" fn pl_blob_put_stream_stub1(_h: u64, _k: RString, _ct: RString) -> FfiFuture {
    oj_plugin_ffi::ready_err("stub")
}
extern "C" fn pl_blob_put_stream_stub2(_h: u64, _id: u64, _b: oj_plugin_ffi::RBytes) -> FfiFuture {
    oj_plugin_ffi::ready_err("stub")
}
extern "C" fn pl_blob_put_stream_stub3(_h: u64, _id: u64) -> FfiFuture {
    oj_plugin_ffi::ready_err("stub")
}
extern "C" fn pl_blob_copy_stub(_h: u64, _src: RString, _dst: RString) -> FfiFuture {
    oj_plugin_ffi::ready_err("stub")
}
extern "C" fn pl_blob_read_range_stub(_h: u64, _k: RString, _o: u64, _l: u64) -> FfiFuture {
    oj_plugin_ffi::ready_err("stub")
}
extern "C" fn pl_blob_close(_h: u64) {}

extern "C" fn pl_blob_list_stub(_h: u64, _op: RString) -> FfiFuture {
    oj_plugin_ffi::ready_err("stub")
}
extern "C" fn pl_blob_meta_stub(_h: u64, _k: RString, _op: RString) -> FfiFuture {
    oj_plugin_ffi::ready_err("stub")
}
static PL_BLOB_VT: BlobBackendVtable = BlobBackendVtable {
    connect: pl_blob_connect,
    put: pl_blob_put,
    get: pl_blob_stub,
    del: pl_blob_stub,
    url: pl_blob_stub,
    upload_url: pl_blob_upload_url,
    content_type: pl_blob_stub,
    close: pl_blob_close,
    put_stream_open: pl_blob_put_stream_stub1,
    put_stream_chunk: pl_blob_put_stream_stub2,
    put_stream_finish: pl_blob_put_stream_stub3,
    put_stream_abort: pl_blob_put_stream_stub3,
    copy: pl_blob_copy_stub,
    move_to: pl_blob_copy_stub,
    read_range: pl_blob_read_range_stub,
    list: pl_blob_list_stub,
    buckets: pl_blob_stub,
    bucket_info: pl_blob_stub,
    metadata: pl_blob_meta_stub,
    versions: pl_blob_meta_stub,
    url_ex: pl_blob_meta_stub,
};

/// 七类加载失败的 Display 文案（运维 / CLI 报错可读，spec §4 失败分类）。
/// 覆盖 `PluginLoadError::fmt` 全部 match 臂。
#[test]
fn plugin_load_error_display_messages() {
    use crate::bridge::plugin_loader::PluginLoadError;
    let cases: [PluginLoadError; 7] = [
        PluginLoadError::FileMissing {
            path: PathBuf::from("/p/plugin"),
        },
        PluginLoadError::PlatformMismatch {
            path: PathBuf::from("/p/x"),
            detail: "glibc 2.31 required".into(),
        },
        PluginLoadError::DependencyResolution {
            path: PathBuf::from("/p/x"),
            loader_text: "read_dir: EACCES".into(),
        },
        PluginLoadError::AbiMismatch {
            plugin: 7,
            host: 8,
            plugin_fp: "plugin-fp".into(),
            host_fp: "host-fp".into(),
        },
        PluginLoadError::SymbolMissing {
            path: PathBuf::from("/p/x"),
            symbol: "oj_plugin_init",
        },
        PluginLoadError::IdentityMismatch {
            expected: "a".into(),
            actual: "b".into(),
        },
        PluginLoadError::InitFailed {
            name: "mini".into(),
            detail: "panic".into(),
        },
    ];
    let msgs: Vec<String> = cases.iter().map(|e| e.to_string()).collect();
    assert!(msgs.iter().all(|m| !m.is_empty()), "Display 不能为空");
    assert!(msgs[0].contains("plugin file missing"), "{0}", msgs[0]);
    assert!(msgs[1].contains("platform mismatch"), "{0}", msgs[1]);
    assert!(
        msgs[2].contains("dependency resolution failed"),
        "{0}",
        msgs[2]
    );
    assert!(msgs[3].contains("ABI mismatch"), "{0}", msgs[3]);
    assert!(msgs[4].contains("symbol missing"), "{0}", msgs[4]);
    assert!(msgs[5].contains("identity mismatch"), "{0}", msgs[5]);
    assert!(msgs[6].contains("init failed"), "{0}", msgs[6]);
}

/// `LoadedPlugin → PluginInfo` 映射（op_plugins / `GET {base}/plugins` 自省输出）。
/// 覆盖 `From<&LoadedPlugin> for PluginInfo` 全字段拷贝。
#[test]
fn loaded_plugin_into_plugin_info_maps_all_fields() {
    use oj_plugin_ffi::PluginDescriptor;
    use oj_plugin_ffi::RString;
    let loaded = LoadedPlugin {
        descriptor: PluginDescriptor {
            name: RString::from("mini"),
            semver: RString::from("0.1.0"),
            abi_version: 8,
            fingerprint: RString::from("fp-1"),
            desc: RString::from("test plugin"),
        },
        registrations: Registrations::default(),
        generic_axes: Vec::new(),
        config_key: None,
        caps: None,
    };
    let info: PluginInfo = (&loaded).into();
    assert_eq!(info.name, "mini");
    assert_eq!(info.semver, "0.1.0");
    assert_eq!(info.abi_version, 8);
    assert_eq!(info.fingerprint, "fp-1");
    assert_eq!(info.description, "test plugin");
    assert_eq!(info.host_abi_version, ABI_VERSION);
    // v0.1.58 移除恒空的 unknown_axes：序列化键集固定为六键（消费方契约钉）；
    // T13 起加第七键 caps（非 db 轴插件为 null）。
    assert_eq!(
        serde_json::to_value(&info).unwrap(),
        serde_json::json!({
            "name": "mini",
            "semver": "0.1.0",
            "abi_version": 8,
            "fingerprint": "fp-1",
            "description": "test plugin",
            "host_abi_version": oj_plugin_ffi::ABI_VERSION,
            "caps": null,
        })
    );
    assert_eq!(PluginInfo::serialized_keys().len(), 7);
}

/// T13：锁内登记面校验——目录多出未登记的库文件 → 点名该文件（增量覆盖残留的典型症状）。
#[test]
fn lock_rejects_extra_library_file_and_names_it() {
    let lock = vec![PluginLockEntry {
        name: "oj-db-mysql".into(),
        abi: ABI_VERSION,
        fingerprint: "fp".into(),
    }];
    // 违规：锁里没有 oj-db-old。
    let files = vec![
        PathBuf::from("/p").join(ffi::plugin_file_name("oj-db-mysql")),
        PathBuf::from("/p").join(ffi::plugin_file_name("oj-db-old")),
    ];
    let e = reject_unlocked_files(&files, &lock).expect_err("extra file must be rejected");
    let msg = e.to_string();
    assert!(
        msg.contains("oj-db-old"),
        "must name the offending file: {msg}"
    );
    assert!(msg.contains("plugins.lock.json"), "{msg}");
    // 合规：目录 ⊆ 锁 → 通过（锁里多出的条目不算错，允许先发锁后发插件）。
    let ok_files = vec![PathBuf::from("/p").join(ffi::plugin_file_name("oj-db-mysql"))];
    assert!(reject_unlocked_files(&ok_files, &lock).is_ok());
}

/// T13：lock 文件缺失 → 不强制（老发布物继续按扫描装配）；存在但坏 JSON → 亦不强制
/// （宁可扫描，不可因锁损坏让整个服务起不来）。
#[test]
fn read_plugins_lock_absent_or_malformed_is_none() {
    let dir = std::env::temp_dir().join(format!("oj-lock-read-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    assert!(read_plugins_lock(&dir).is_none(), "absent lock -> None");
    std::fs::write(dir.join("plugins.lock.json"), b"not json").unwrap();
    assert!(read_plugins_lock(&dir).is_none(), "malformed lock -> None");
    std::fs::write(
        dir.join("plugins.lock.json"),
        br#"[{"name":"mini","abi":12,"fingerprint":"f"}]"#,
    )
    .unwrap();
    let lock = read_plugins_lock(&dir).expect("valid lock parsed");
    assert_eq!(lock.len(), 1);
    assert_eq!(lock[0].name, "mini");
    let _ = std::fs::remove_dir_all(&dir);
}

/// should-fix：锁 ↔ 实物**反向**对账。「只查多出来的文件」是半把锁——少拷与混版同样是
/// 整体拷贝失败的证据，而且症状更隐蔽（缺插件的能力表现为 unsupported、混版表现为
/// fingerprint 不符）。两者都只告警不拒载，故断言的是文案而非 Err。
#[test]
fn lock_divergences_report_missing_and_mismatched_entries() {
    use oj_plugin_ffi::{PluginDescriptor, RString};
    let mk = |name: &str, abi: u32, fp: &str| LoadedPlugin {
        descriptor: PluginDescriptor {
            name: RString::from(name),
            semver: RString::from("0.1.0"),
            abi_version: abi,
            fingerprint: RString::from(fp),
            desc: RString::from("test plugin"),
        },
        registrations: Registrations::default(),
        generic_axes: Vec::new(),
        config_key: None,
        caps: None,
    };
    let lock = vec![
        PluginLockEntry {
            name: "oj-db-mysql".into(),
            abi: ABI_VERSION,
            fingerprint: "fp-a".into(),
        },
        PluginLockEntry {
            name: "mini-kv".into(),
            abi: ABI_VERSION,
            fingerprint: "fp-b".into(),
        },
    ];

    // 一致：零告警（不放行任何噪音，否则告警会被无视）。
    let same = vec![
        mk("oj-db-mysql", ABI_VERSION, "fp-a"),
        mk("mini-kv", ABI_VERSION, "fp-b"),
    ];
    assert!(lock_divergences(&same, &lock).is_empty());

    // 混版：fingerprint 不符（同 abi）→ 点名 + 带双方值。
    let mixed = vec![
        mk("oj-db-mysql", ABI_VERSION, "fp-STALE"),
        mk("mini-kv", ABI_VERSION, "fp-b"),
    ];
    let w = lock_divergences(&mixed, &lock);
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("oj-db-mysql"), "{w:?}");
    assert!(w[0].contains("fp-STALE") && w[0].contains("fp-a"), "{w:?}");
    assert!(w[0].contains("plugins.lock.json"), "{w:?}");

    // 少拷：锁里 mini-kv 没有实物 → 点名缺失清单。
    let missing = vec![mk("oj-db-mysql", ABI_VERSION, "fp-a")];
    let w = lock_divergences(&missing, &lock);
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("mini-kv"), "{w:?}");
    assert!(w[0].contains("missing"), "{w:?}");
    // 加载出锁外插件（扫描模式已拒载）不在此重复报。
    let extra = vec![mk("ghost", ABI_VERSION, "fp-z")];
    let w = lock_divergences(&extra, &lock);
    assert_eq!(w.len(), 1, "只应报两条缺失，不报未登记项: {w:?}");
}

/// T13：ABI 不匹配文案必须同时给出双方 fingerprint 与「整体拷贝、禁止增量覆盖」处置。
#[test]
fn abi_mismatch_message_carries_both_fingerprints_and_remedy() {
    let e = PluginLoadError::AbiMismatch {
        plugin: 11,
        host: 12,
        plugin_fp: "plugin-fp".into(),
        host_fp: "host-fp".into(),
    };
    let msg = e.to_string();
    assert!(
        msg.contains("plugin=11") && msg.contains("host=12"),
        "{msg}"
    );
    assert!(
        msg.contains("plugin-fp") && msg.contains("host-fp"),
        "{msg}"
    );
    assert!(msg.contains("禁止增量覆盖"), "{msg}");
}

/// blob 装配期 connect 成功 + 三类失败（同 kv：合一个用例避免并行互踩模式开关）。
/// 成功路径断言：后端名 + cfg JSON 按值原样过线（spec §3 有意的边界）。
#[tokio::test]
async fn given_blob_vtable_when_backend_connect_then_forwarded_and_errs_name_the_stage() {
    *PL_BLOB_MODE.lock().unwrap() = 0;
    blob_backend_connect(&PL_BLOB_VT, "s3", r#"{"bucket":"b"}"#)
        .await
        .unwrap();
    let (name, cfg) = PL_BLOB_GOT.lock().unwrap().clone();
    assert_eq!((name.as_str(), cfg.as_str()), ("s3", r#"{"bucket":"b"}"#));
    *PL_BLOB_MODE.lock().unwrap() = 1;
    let e = connect_err(blob_backend_connect(&PL_BLOB_VT, "s3", "{}").await);
    assert!(e.contains("blob connect") && e.contains("s3 down"), "{e}");
    *PL_BLOB_MODE.lock().unwrap() = 2;
    let e = connect_err(blob_backend_connect(&PL_BLOB_VT, "s3", "{}").await);
    assert!(e.contains("blob connect decode"), "{e}");
    *PL_BLOB_MODE.lock().unwrap() = 3;
    let e = connect_err(blob_backend_connect(&PL_BLOB_VT, "s3", "{}").await);
    assert!(e.contains("blob connect: missing handle"), "{e}");
    *PL_BLOB_MODE.lock().unwrap() = 0;
}
