//! cargo xtask：构建/拷贝/预检开发工具（spec §4 产物路径 + §决策表"插件独立编译"）。
//!
//!   cargo xtask bin                 编译 oj（release）+ 拷入 <repo>/bin/
//!   cargo xtask plugin <name>      编译 oj-<name>（release）+ 拷入 <repo>/bin/plugins/<triple>/
//!   cargo xtask plugin <name> --check   复用 PluginLoader 预检（ABI/身份/semver/按轴符号探测，
//!                                       输出 desc 与 provided axes）
//!   cargo xtask build              编译 oj + 全部第一方插件（release）并归置到 bin/
//!   cargo xtask smoke --bin <oj>   发行门禁：把构建机才有的 JS 源临时改名后跑最小
//!                                  `oj build`，验证产物不依赖构建机绝对路径
//!
//! 所有产物统一归置到 <repo>/bin/：
//!   - 主程序 oj            -> bin/oj
//!   - 插件 cdylib 构件     -> bin/plugins/<host-triple>/
//!   - DevKit 文档        -> bin/devkit/（docs/devkit + sample/global.d.ts）
//!
//! 发行布局与插件加载器默认发现路径（<exe>/plugins、<workspace_root>/bin/plugins）同形。
//!
//! --check 在本子进程跑，PluginLoader 的 forget 语义无碍（进程退出即回收）；
//! 复用 Task 3.2 同一加载入口保证预检与真实装配一致。

use only_js::bridge::plugin_loader::{PluginManifestEntry, host_context, load_manifest};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// 全部第一方插件名（与 plugins/ 下 crate 对应）。
const PLUGINS: &[&str] = &[
    "es",
    "db-mysql",
    "db-postgres",
    "db-jdbc",
    "blob-s3",
    "bus-kafka",
    "bus-rabbitmq",
    "kv-redis",
    "auth",
    "mail",
    "ldap",
    "predict",
    "xlsx-sheet",
];

/// 以绝对路径声明扩展 JS 的依赖 crate（与根 crate `build.rs` 的 `CRATES` 同步）。
/// `cargo xtask smoke` 需要把它们从磁盘上「拿走」，以模拟非构建机环境。
const SMOKE_CRATES: [&str; 5] = [
    "deno_web",
    "deno_fetch",
    "deno_net",
    "deno_websocket",
    "deno_webidl",
];

fn root() -> PathBuf {
    // tools/xtask -> 仓库根（向上两级）。
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn host_triple() -> String {
    let out = Command::new("rustc")
        .arg("-vV")
        .output()
        .expect("run rustc -vV");
    let stdout = String::from_utf8(out.stdout).expect("rustc -vV utf8");
    stdout
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .expect("host line in rustc -vV")
        .to_string()
}

/// 发行目标 triple：`--target`（main 解析后写入 env `OJ_XTASK_TARGET`）或直接设该 env
/// （deploy.sh 转发 `OJ_RELEASE_TRIPLE` 用）优先；缺省或与 host 相同时回落 host——
/// 此时产物仍落 `target/release`、不加 `--target`，行为与无覆盖逐字节一致（CI 不受影响）。
/// （spec：docs/2026-12-16-local-release-design.md §4.1）
fn target_triple() -> String {
    if let Ok(t) = env::var("OJ_XTASK_TARGET") {
        let t = t.trim();
        if !t.is_empty() && t != host_triple() {
            return t.to_string();
        }
    }
    host_triple()
}

/// 是否交叉构建（target != host）：产物源目录切到 `target/<triple>/release`，
/// 且 plugins.lock 跳过生成（跨平台不可 dlopen 预检——CI 三腿均原生，不受影响）。
fn is_cross() -> bool {
    target_triple() != host_triple()
}

/// cargo 构建命令：env `OJ_CARGO_WRAPPER`（如 `xwin`）作为首个子命令前置注入
/// （`cargo xwin build`）——交叉构建的环境注入（MSVC CRT/SDK、clang-cl）由 wrapper
/// 统一完成，xtask 与 wrapper 走同一次 cargo 构建，避免双路径编译指纹分叉。
fn new_cargo() -> Command {
    let mut c = Command::new("cargo");
    if let Ok(w) = env::var("OJ_CARGO_WRAPPER") {
        let w = w.trim();
        if !w.is_empty() {
            c.arg(w);
        }
    }
    c
}

/// 产物子目录：交叉时 `<target-dir>/<triple>/release`，host 时 `<target-dir>/release`。
/// base 取 env `CARGO_TARGET_DIR`（cargo 自动尊重，xtask 取件路径须同源）——linux 腿在
/// Apple 容器内以 `CARGO_TARGET_DIR=target-linux` 与 mac host 构建隔离各自的
/// `target/release`，否则两平台指纹互顶、缓存永不命中；未设时回落 `<repo>/target`
/// （行为与今日一致）。
fn release_dir() -> PathBuf {
    let base = env::var("CARGO_TARGET_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| root().join("target"));
    if is_cross() {
        base.join(target_triple()).join("release")
    } else {
        base.join("release")
    }
}

/// 平台可执行后缀（按 target triple 推导，替换 `cfg!(target_os)` 硬编码——交叉时
/// 编译期平台与目标平台分叉）。
fn exe_suffix(triple: &str) -> &'static str {
    if triple.contains("windows") {
        ".exe"
    } else {
        ""
    }
}

/// cdylib 扩展名（按 target triple 推导）。
fn cdylib_ext(triple: &str) -> &'static str {
    if triple.contains("windows") {
        ".dll"
    } else if triple.contains("darwin") {
        ".dylib"
    } else {
        ".so"
    }
}

/// 主程序可执行文件名（按 target 平台带后缀）。
fn oj_exe_name() -> String {
    format!("oj{}", exe_suffix(&target_triple()))
}

fn bin_dir() -> PathBuf {
    root().join("bin")
}

/// 编译产物名（crate `oj-<name>` 的 rustc 产物名，`-`→`_`；按 target triple 推导）。
fn build_artifact_name(name: &str) -> String {
    let lib = format!("oj_{}", name.replace('-', "_"));
    let ext = cdylib_ext(&target_triple());
    if ext == ".dll" {
        format!("{lib}{ext}")
    } else {
        format!("lib{lib}{ext}")
    }
}

/// 插件存放文件名（= loader `plugin_file_name`，以 descriptor.name 为名，与产物名解耦；
/// 按 target triple 推导）。
fn plugin_file_name(name: &str) -> String {
    let ext = cdylib_ext(&target_triple());
    if ext == ".dll" {
        format!("{name}{ext}")
    } else {
        format!("lib{name}{ext}")
    }
}

/// 编译整个 workspace（release）。
///
/// 必须用 `--workspace` 而非 `-p oj` / `-p oj-<name>`：deno_core/v8 的 feature 归一化在
/// `-p` 构建与 `--workspace` 构建间不同，会导致 v8 被按不同 fingerprint 重编，进而 rusty_v8
/// 静态库（target/release/gn_out/obj/librusty_v8.a）找不到。`--workspace` 构建是权威的
/// release 构建路径（CLAUDE.md 亦以 `cargo build --workspace --release` 为准）。
///
/// 必须带 `--exclude xtask`：xtask 经 `cargo run -p xtask` 启动后是**运行中的进程**，其 exe
/// 在 Windows 上被锁定；而 `-p` 与 `--workspace` 的 feature 归一化不同会使 cargo 认为 xtask
/// 需要 relink，进而尝试删除运行中的 xtask.exe → "Access is denied (os error 5)"。xtask 自身
/// 也不是发行产物（bin/ 只放 oj + 插件），排除后其余成员的归一化不受影响（xtask 未对共享
/// 依赖启用额外 feature）。
fn build_workspace_release() -> Result<(), String> {
    let mut c = new_cargo();
    // --exclude oj-cert：独立签名工具（tools/，不随发行包、不进 bin/），无需随
    // 每次 xtask 构建连带编译 rsa/clap 依赖树。
    c.args([
        "build",
        "--workspace",
        "--exclude",
        "xtask",
        "--exclude",
        "oj-cert",
        "--release",
    ]);
    if is_cross() {
        c.arg("--target").arg(target_triple());
    }
    let status = c
        .status()
        .map_err(|e| format!("spawn cargo build --workspace --release: {e}"))?;
    if !status.success() {
        return Err("cargo build --workspace --release failed".to_string());
    }
    Ok(())
}

/// 可执行产物的落盘拷贝：写临时文件后 rename 换 vnode。macOS 对已签名 Mach-O
/// 的就地截断改写会使该 vnode 的代码签名缓存永久失效——execve 直接 SIGKILL
/// （zsh: killed），而 codesign -v 读盘校验却通过，极难排查。
fn copy_bin(src: &Path, dst: &Path) -> Result<(), String> {
    let tmp = dst.with_extension("tmp");
    fs::copy(src, &tmp)
        .and_then(|_| fs::rename(&tmp, dst))
        .map_err(|e| format!("copy {} -> {}: {e}", src.display(), dst.display()))?;
    println!("copied {} -> {}", src.display(), dst.display());
    Ok(())
}

/// 编译并拷贝主程序 oj -> bin/oj[.exe]（交叉时源取 `target/<triple>/release`）。
fn build_bin() -> Result<(), String> {
    build_workspace_release()?;
    let src = release_dir().join(oj_exe_name());
    let dst = bin_dir().join(oj_exe_name());
    fs::create_dir_all(bin_dir()).map_err(|e| format!("mkdir {}: {e}", bin_dir().display()))?;
    copy_bin(&src, &dst)?;
    Ok(())
}

fn build_and_copy(name: &str) -> Result<(), String> {
    build_workspace_release()?;
    let triple = target_triple();
    let dst_dir = bin_dir().join("plugins").join(&triple);
    fs::create_dir_all(&dst_dir).map_err(|e| format!("mkdir {}: {e}", dst_dir.display()))?;
    let src = release_dir().join(build_artifact_name(name));
    let dst = dst_dir.join(plugin_file_name(name));
    copy_bin(&src, &dst)?;
    if name == "db-jdbc" {
        stage_jdbc_bridge(&dst_dir)?;
    }
    Ok(())
}

/// oj-db-jdbc 的桥 jar 源（gradle shadowJar 产物）。
fn jdbc_bridge_src_jar() -> PathBuf {
    root()
        .join("java")
        .join("jdbc-bridge")
        .join("build")
        .join("libs")
        .join("oj-jdbc-bridge.jar")
}

/// 归置 oj-db-jdbc 的 Java 桥：bridge jar -> `<dst>/jdbc/`，并备好 `jdbc/drivers/` 空投
/// 目录（T12 spawn 契约：jar 独占 `-cp`，`drivers_dir` 以 args[0] 透传给 Bridge，由
/// Bridge 的 URLClassLoader 加载驱动——驱动 jar 不进 -cp）。缺 jar 是发行门禁失败，
/// 清晰报错指向 gradlew 构建，不做静默跳过。
fn stage_jdbc_bridge(dst_dir: &Path) -> Result<(), String> {
    stage_jdbc_bridge_at(&jdbc_bridge_src_jar(), dst_dir)
}

fn stage_jdbc_bridge_at(src: &Path, dst_dir: &Path) -> Result<(), String> {
    if !src.is_file() {
        return Err(format!(
            "oj-db-jdbc 需要 Java 桥 jar：{} 不存在——先 `cd java/jdbc-bridge && ./gradlew shadowJar`",
            src.display()
        ));
    }
    let jdbc_dir = dst_dir.join("jdbc");
    let drivers_dir = jdbc_dir.join("drivers");
    fs::create_dir_all(&drivers_dir)
        .map_err(|e| format!("mkdir {}: {e}", drivers_dir.display()))?;
    copy_bin(src, &jdbc_dir.join("oj-jdbc-bridge.jar"))?;
    let readme = drivers_dir.join("README.md");
    if !readme.exists() {
        fs::write(&readme, JDBC_DRIVERS_README)
            .map_err(|e| format!("write {}: {e}", readme.display()))?;
    }
    Ok(())
}

const JDBC_DRIVERS_README: &str = "\
# JDBC drivers（drop-in）

把目标数据库的 JDBC 驱动 jar 放进本目录（如达梦 DmJdbcDriver、MySQL
mysql-connector-j）。插件配置里 `drivers_dir` 指向本目录；桥进程经独立
URLClassLoader 加载驱动，驱动 jar 不要放进 -cp。

桥 jar 本体与构建方式见 `java/jdbc-bridge/README.md`
（`cd java/jdbc-bridge && ./gradlew shadowJar`）。
";

/// 递归拷贝目录（std 的 `fs::copy_dir_all` 尚未稳定，此处最小实现）。
fn copy_dir_all(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &to)?;
        } else {
            fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

/// 归置 devkit（docs/devkit 四件：api-manual / scenarios / README / SKILL +
/// docs/oidc-{integration,implementation}.md + sample/global.d.ts +
/// sample/types/oj-modules.d.ts）-> bin/devkit/。
/// `oj-modules.d.ts` 是**非模块**的 ambient 兜底（`declare module "#*"`），为 `#` 导入
/// 别名提供兜底——必须与 global.d.ts 一并分发，否则业务项目编辑器仍会对无法静态
/// 定位的 `#` 导入报 TS2307。
/// 仅 `build` 全量归置时调用；`bin`/`plugin` 单体子命令不拖文档。
fn copy_devkit() -> Result<(), String> {
    let src_dir = root().join("docs").join("devkit");
    let dst_dir = bin_dir().join("devkit");
    // 旧拷贝整体替换，避免残留已从源里删除的文件。
    if dst_dir.exists() {
        fs::remove_dir_all(&dst_dir).map_err(|e| format!("rm -rf {}: {e}", dst_dir.display()))?;
    }
    copy_dir_all(&src_dir, &dst_dir)
        .map_err(|e| format!("copy {} -> {}: {e}", src_dir.display(), dst_dir.display()))?;
    // OIDC 手册随包分发（api-manual §8 引用了它们；文件名保持与仓库 docs/ 一致）。
    for name in ["oidc-integration.md", "oidc-implementation.md"] {
        let src = root().join("docs").join(name);
        fs::copy(&src, dst_dir.join(name))
            .map_err(|e| format!("copy {} -> devkit: {e}", src.display()))?;
    }
    let dts_src = root().join("sample").join("global.d.ts");
    let dts_dst = dst_dir.join("global.d.ts");
    fs::copy(&dts_src, &dts_dst)
        .map_err(|e| format!("copy {} -> {}: {e}", dts_src.display(), dts_dst.display()))?;
    // `#` 别名兜底（非模块 .d.ts，不能并入 global.d.ts——模块文件里的 ambient 失效）。
    let alias_src = root().join("sample").join("types").join("oj-modules.d.ts");
    let alias_dst = dst_dir.join("oj-modules.d.ts");
    fs::copy(&alias_src, &alias_dst).map_err(|e| {
        format!(
            "copy {} -> {}: {e}",
            alias_src.display(),
            alias_dst.display()
        )
    })?;
    println!("copied devkit -> {}", dst_dir.display());
    Ok(())
}

/// build 末尾产出 `bin/plugins/<triple>/plugins.lock.json`：随包发布的插件清单
/// `[{name, abi, fingerprint}]`。运行期 loader 据此拒绝锁外残留 `.so`（增量覆盖的典型症状，
/// 详见 plugin_loader::PluginLoadError::ExtraPluginFile）。abi/fingerprint 取自真实加载到的
/// 插件描述符（与运行期装配同一 `load_manifest` 入口），确保锁与产物严格一致。
fn write_plugins_lock() -> Result<(), String> {
    // 交叉构建（如 mac 上经 cargo-xwin 产 windows dll）：本机无法 dlopen 目标平台
    // cdylib 做加载预检，lock 由目标平台的原生构建生成（CI 三腿均原生，不受影响）。
    if is_cross() {
        println!(
            "cross build ({}) — skip plugins.lock (generated by native target build)",
            target_triple()
        );
        return Ok(());
    }
    let dir = bin_dir().join("plugins").join(host_triple());
    if !dir.is_dir() {
        return Ok(());
    }
    let manifest: Vec<PluginManifestEntry> = PLUGINS
        .iter()
        .map(|n| PluginManifestEntry {
            name: n.to_string(),
            semver_pin: None,
        })
        .collect();
    let host = host_context();
    // 占位 cfg：需要装配期 cfg 的插件（如 auth）给 jwt_secret 占位，其余 `{}`——
    // 与 `check` 同一取值路径（端点配置校验在服务器装配层做，此处只验证可加载性）。
    let cfg_for = |name: &str, _config_key: Option<&str>| -> String {
        match name {
            "auth" => r#"{"jwt_secret":"precheck"}"#.to_string(),
            _ => "{}".to_string(),
        }
    };
    let loaded = load_manifest(&dir, &manifest, host, &cfg_for)
        .map_err(|e| format!("plugins lock: load failed: {e}"))?;
    let lock: Vec<serde_json::Value> = loaded
        .iter()
        .map(|p| {
            serde_json::json!({
                "name": p.descriptor.name[..],
                "abi": p.descriptor.abi_version,
                "fingerprint": p.descriptor.fingerprint[..],
            })
        })
        .collect();
    let path = dir.join("plugins.lock.json");
    fs::write(&path, serde_json::to_string_pretty(&lock).unwrap())
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    println!("wrote plugins lock -> {}", path.display());
    Ok(())
}

/// 预检：经 PluginLoader（与真实装配同一入口）加载校验。cfg 传 `{}`（端点配置校验在
/// 服务器装配层做，此处只验证可加载性）。
fn check(name: &str) -> Result<(), String> {
    let dir = bin_dir().join("plugins").join(host_triple());
    // db-jdbc 预检：除 cdylib 可加载性外，Java 桥 jar 必须已归置（与 build 同一落点）。
    if name == "db-jdbc" && !dir.join("jdbc").join("oj-jdbc-bridge.jar").is_file() {
        return Err(format!(
            "桥 jar 未归置：{} 不存在——先 `cargo xtask plugin db-jdbc`（其内部要求 java/jdbc-bridge 已 `./gradlew shadowJar`）",
            dir.join("jdbc").join("oj-jdbc-bridge.jar").display()
        ));
    }
    let manifest = vec![PluginManifestEntry {
        name: name.to_string(),
        semver_pin: None,
    }];
    let host = host_context();
    // 预检只验证可加载性（ABI/身份/semver/按轴符号探测）：需要装配期 cfg 的插件给占位值，
    // 真实 cfg 由服务器装配层注入（serve_cmd::plugin_cfg）。
    let cfg_for = |_name: &str, _config_key: Option<&str>| -> String {
        match _name {
            "auth" => r#"{"jwt_secret":"precheck"}"#.to_string(),
            _ => "{}".to_string(),
        }
    };
    let loaded = load_manifest(&dir, &manifest, host, &cfg_for)
        .map_err(|e| format!("precheck failed: {e}"))?;
    let p = &loaded[0];
    let d = &p.descriptor;
    // 类型化轴渲染表：与 plugin_loader::TYPED_AXES（pub(crate)）对账——加轴漏改此处
    // → 预检渲染缺轴（可读报错面），plugin_loader 测试 `given_axes_table_when_provides_*`
    // 钉 TYPED_AXES 与 provides 同步。
    const PRECHECK_AXES: &[&str] = &[
        "es", "db", "blob", "bus", "kv", "auth", "mq", "mail", "ldap", "sheet",
    ];
    let mut provided: Vec<&str> = Vec::with_capacity(PRECHECK_AXES.len());
    for a in PRECHECK_AXES {
        let present = p
            .registrations
            .provides(a)
            .ok_or_else(|| format!("PRECHECK_AXES 与 provides 判定不同步，请同步：未知轴 '{a}'"))?;
        if present {
            provided.push(a);
        }
    }
    println!(
        "ok: {} {} (abi {}) — {}",
        &d.name[..],
        &d.semver[..],
        d.abi_version,
        &d.desc[..]
    );
    println!("provided axes: [{}]", provided.join(", "));
    Ok(())
}

/// 发行门禁：验证打包二进制在「构建机才有的 JS 源」缺席时仍能初始化 JsRuntime。
///
/// 手段：把 deno_* 依赖源码目录与两个自身 bootstrap 临时改名，跑一次最小 `oj build`
/// （introspect 路径必然初始化 JsRuntime）——任何残留的 `LoadedFromFsDuringSnapshot`
/// 依赖都会在此 ENOENT；内嵌实现不受影响。改动见 CHANGELOG v0.1.12。
fn smoke(bin: &Path) -> Result<(), String> {
    let bin = fs::canonicalize(bin).map_err(|e| format!("resolve {}: {e}", bin.display()))?;
    if !bin.is_file() {
        return Err(format!("smoke: 不是文件：{}", bin.display()));
    }

    let probe = env::temp_dir().join(format!("oj-smoke-{}", std::process::id()));
    let _ = fs::remove_dir_all(&probe);
    let src = probe.join("src").join("web").join("hello");
    fs::create_dir_all(&src).map_err(|e| format!("mkdir {}: {e}", src.display()))?;
    fs::write(
        src.join("api.ts"),
        "export default { get() { json.ok({ ok: true }); } };\n",
    )
    .map_err(|e| format!("write api.ts: {e}"))?;
    fs::write(
        probe.join("src").join("web").join("manifest.yaml"),
        "name: web\ndesc: probe\nversion: 0.1.0\n",
    )
    .map_err(|e| format!("write manifest.yaml: {e}"))?;

    let targets = smoke_targets()?;
    println!(
        "smoke: hiding {} build-machine source path(s) ...",
        targets.len()
    );
    // 守护在函数返回/panic 展开时无条件还原。
    let _hider = SourceHider::new(targets)?;

    let out = Command::new(&bin)
        .current_dir(&probe)
        .args(["build", "-d", "src", "-o", "out"])
        .output()
        .map_err(|e| format!("run {}: {e}", bin.display()))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() || !stdout.contains("module(s)") {
        return Err(format!(
            "发布门禁失败：{} 在「源文件缺席」环境无法完成 `oj build` —— 该产物仍依赖构建机路径。\n\
             exit={:?}\n--- stdout ---\n{stdout}--- stderr ---\n{stderr}",
            bin.display(),
            out.status.code()
        ));
    }
    let _ = fs::remove_dir_all(&probe);
    println!(
        "smoke ok: {} 在源文件缺席环境完成 `oj build`",
        bin.display()
    );
    Ok(())
}

/// 门禁要临时隐藏的路径：两个自身 bootstrap + deno_* 依赖源码目录。
fn smoke_targets() -> Result<Vec<PathBuf>, String> {
    let mut targets = vec![
        root().join("src").join("bridge").join("bootstrap.js"),
        root()
            .join("oj")
            .join("src")
            .join("test_ext")
            .join("test_bootstrap.js"),
    ];
    let lock = fs::read_to_string(root().join("Cargo.lock"))
        .map_err(|e| format!("read Cargo.lock: {e}"))?;
    let cargo_home = env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".cargo"));
    for krate in SMOKE_CRATES {
        let version = lock_version(&lock, krate)
            .ok_or_else(|| format!("Cargo.lock 中找不到 `{krate}` 的版本"))?;
        let dir = find_crate_dir(&cargo_home, krate, &version)
            .ok_or_else(|| format!("找不到 {krate}-{version} 源码目录（先 cargo fetch）"))?;
        targets.push(dir);
    }
    Ok(targets)
}

/// 临时改名守护：Drop 时还原（含 panic 展开；进程被硬杀除外 —— `new` 会先做残留恢复）。
#[derive(Debug)]
struct SourceHider {
    /// (原路径, 备份路径)
    pairs: Vec<(PathBuf, PathBuf)>,
}

impl SourceHider {
    fn new(targets: Vec<PathBuf>) -> Result<Self, String> {
        let mut pairs: Vec<(PathBuf, PathBuf)> = Vec::new();
        let hide = |pairs: &mut Vec<(PathBuf, PathBuf)>| -> Result<(), String> {
            for orig in targets {
                let bak = bak_path(&orig);
                // 上次中断残留：先还原再隐藏，避免把仓库/registry 留在缺失状态。
                if !orig.exists() && bak.exists() {
                    fs::rename(&bak, &orig)
                        .map_err(|e| format!("recover {}: {e}", orig.display()))?;
                    println!("smoke: recovered leftover {}", orig.display());
                }
                // 双份并存（上次中断于 hide 后，cargo 又重新解包出 orig）：orig 是 cargo
                // 认的真相（registry src 目录由 crates.io 哨兵钉死、内容同版本必然一致），
                // 孤儿 bak 只会挡住下面的 rename（os error 66）——清掉。
                if orig.exists() && bak.exists() {
                    fs::remove_dir_all(&bak)
                        .map_err(|e| format!("drop orphan bak {}: {e}", bak.display()))?;
                    println!("smoke: dropped orphan bak {}", bak.display());
                }
                if !orig.exists() {
                    return Err(format!("smoke: 待隐藏路径不存在：{}", orig.display()));
                }
                fs::rename(&orig, &bak).map_err(|e| format!("hide {}: {e}", orig.display()))?;
                pairs.push((orig, bak));
            }
            Ok(())
        };
        if let Err(e) = hide(&mut pairs) {
            // 半途失败：Self 尚未构造、Drop 接管不到——必须就地还原已隐藏的路径，
            // 否则仓库/registry 被留在缺失状态（构建当场报 include_str 找不到文件）。
            for (orig, bak) in &pairs {
                if bak.exists() {
                    let _ = fs::rename(bak, orig);
                }
            }
            return Err(e);
        }
        Ok(Self { pairs })
    }
}

impl Drop for SourceHider {
    fn drop(&mut self) {
        for (orig, bak) in &self.pairs {
            if bak.exists() {
                let _ = fs::rename(bak, orig);
            }
        }
    }
}

fn bak_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!("{name}.oj-smoke-bak"))
}

/// 从 Cargo.lock 取版本（与根 crate `build.rs` 同款朴素解析，避免额外依赖）。
fn lock_version(lock: &str, name: &str) -> Option<String> {
    let needle = format!("name = \"{name}\"");
    let mut lines = lock.lines();
    while let Some(line) = lines.next() {
        if line.trim() != needle {
            continue;
        }
        for line in lines.by_ref() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("version = \"") {
                return Some(rest.trim_end_matches('"').to_string());
            }
            if line.starts_with("[[package]]") {
                break;
            }
        }
    }
    None
}

/// 依赖源码目录：优先 `vendor/`（cargo vendor），其次 CARGO_HOME registry（目录名带哈希）。
/// 多个 registry 候选时取排序后的第一个命中（read_dir 顺序不保证；曾取最后一个，选择不定）。
fn find_crate_dir(cargo_home: &Path, krate: &str, version: &str) -> Option<PathBuf> {
    let vendored = root().join("vendor").join(krate);
    if vendored.is_dir() {
        return Some(vendored);
    }
    let registry_src = cargo_home.join("registry").join("src");
    let mut hashes: Vec<PathBuf> = fs::read_dir(registry_src)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .collect();
    hashes.sort();
    for h in hashes {
        let candidate = h.join(format!("{krate}-{version}"));
        if candidate.is_dir() {
            return Some(candidate);
        }
    }
    None
}

fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn usage() -> ! {
    eprintln!(
        "usage: cargo xtask <bin | plugin <name> [--check] | build | smoke --bin <path> | jdbc-drivers [--dir <path>]>"
    );
    std::process::exit(2)
}

/// REQ-A4 随包三件套（pinned；Apache-2.0 均允许再分发）。自备四件
/// （Snowflake/Databricks/DuckDB/HeavyDB）不在此表——体积或上游废弃，指引见
/// docs/devkit/plugins/jdbc.md 分发矩阵。升级行须同步改该矩阵并重跑 e2e_driver_smoke 腿。
const JDBC_BUNDLED: &[(&str, &str)] = &[
    (
        "trino-jdbc-484.jar",
        "io/trino/trino-jdbc/484/trino-jdbc-484.jar",
    ),
    // 注意 classifier 必须是 -all-dependencies（内嵌 slf4j）；-all 缺 slf4j 两个
    // 驱动类实例化即 NoClassDefFoundError（e2e_driver_smoke 实证，v0.1.144）。
    (
        "clickhouse-jdbc-0.11.2-all-dependencies.jar",
        "com/clickhouse/clickhouse-jdbc/0.11.2/clickhouse-jdbc-0.11.2-all-dependencies.jar",
    ),
    (
        "kyuubi-hive-jdbc-shaded-1.12.0.jar",
        "org/apache/kyuubi/kyuubi-hive-jdbc-shaded/1.12.0/kyuubi-hive-jdbc-shaded-1.12.0.jar",
    ),
];

/// drivers 目录解析：显式 `--dir` 原样；缺省按发行布局
/// `<bin>/plugins/<host-triple>/jdbc/drivers/`。注意：该目录只是**下载落位缺省**，
/// 运行期 PluginLoader 只发现 `.so` 插件、不会自动扫它——sidecar 的 drivers_dir
/// 仍须经 db 配置（`drivers_dir:`）显式指向（docs/devkit/plugins/jdbc.md 自备四步）。
fn jdbc_drivers_dir(explicit: Option<&Path>) -> PathBuf {
    match explicit {
        Some(d) => d.to_path_buf(),
        None => bin_dir()
            .join("plugins")
            .join(host_triple())
            .join("jdbc")
            .join("drivers"),
    }
}

/// 本地文件 sha1（走系统 shasum/sha1sum——xtask 与主命令同走系统工具，零新增依赖）。
fn sha1_of(path: &Path) -> Result<String, String> {
    let tools: [&[&str]; 2] = [&["shasum", "-a", "1"], &["sha1sum"]];
    for tool in tools {
        if let Ok(out) = Command::new(tool[0])
            .args(tool[1..].iter())
            .arg(path)
            .output()
            && out.status.success()
        {
            return Ok(String::from_utf8_lossy(&out.stdout)
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_string());
        }
    }
    Err("PATH 上无 shasum/sha1sum，无法校验".into())
}

/// Maven Central 的 `<url>.sha1` 伴随校验和。
fn fetch_sha1(url: &str) -> Result<String, String> {
    let out = Command::new("curl")
        .args([
            "-fsSL",
            "--retry",
            "3",
            "--connect-timeout",
            "15",
            "--max-time",
            "60",
        ])
        .arg(format!("{url}.sha1"))
        .output()
        .map_err(|e| format!("spawn curl: {e}"))?;
    if !out.status.success() {
        return Err(format!("sha1 获取失败: {url}.sha1"));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_string())
}

/// 下载随包三件套进 drivers 目录（幂等：同名 jar 在场先过 sha1 校验——残缺/
/// 篡改即重下，评审修复；新下载落盘后同样校验），随后打印自备四件指引。
/// 走系统 curl（xtask 零新增 HTTP 依赖）。
fn jdbc_drivers(explicit: Option<&Path>) -> Result<(), String> {
    let dir = jdbc_drivers_dir(explicit);
    fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    for (name, path) in JDBC_BUNDLED {
        let dest = dir.join(name);
        let url = format!("https://repo1.maven.org/maven2/{path}");
        let expected = fetch_sha1(&url)?;
        if dest.is_file() {
            let actual = sha1_of(&dest)?;
            if actual == expected {
                println!("skip {} (sha1 ok)", dest.display());
                continue;
            }
            println!("{} sha1 不符（残缺或损坏），重下", dest.display());
        }
        println!("fetch {url}");
        let status = Command::new("curl")
            .args([
                "-fSL",
                "--retry",
                "3",
                "--connect-timeout",
                "15",
                "--max-time",
                "300",
                "--silent",
                "--show-error",
                "-o",
            ])
            .arg(&dest)
            .arg(&url)
            .status()
            .map_err(|e| format!("spawn curl: {e}"))?;
        if !status.success() {
            let _ = fs::remove_file(&dest);
            return Err(format!("download failed: {url}"));
        }
        let actual = sha1_of(&dest)?;
        if actual != expected {
            let _ = fs::remove_file(&dest);
            return Err(format!(
                "sha1 不符: {url}（期望 {expected}，实际 {actual}）"
            ));
        }
        println!("→ {} (sha1 ok)", dest.display());
    }
    println!(
        "\n自备四件（不随包；坐标与指引见 docs/devkit/plugins/jdbc.md 分发矩阵）：\n  \
         Snowflake  net.snowflake:snowflake-jdbc:4.4.1（99MB）\n  \
         Databricks com.databricks:databricks-jdbc:3.4.5（43MB，Java 11+）\n  \
         DuckDB     org.duckdb:duckdb_jdbc:2.0.1.0（81MB，离线可用）\n  \
         HeavyDB    ai.heavy:heavyai-jdbc:6.1.0（上游已废弃，须自构 fat jar）\n\
         同目录避免同名不同版（共享 UCL，装载按文件名排序先到先得）。"
    );
    Ok(())
}

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        usage();
    }
    // `--target <triple>`：发行目标平台（本地交叉编译用，spec
    // docs/2026-12-16-local-release-design.md §4.1）。写入 env 供 target_triple() 统一
    // 取值——deploy.sh 等外部编排走同名 env 直设，无需过参。
    if let Some(i) = args.iter().position(|a| a == "--target") {
        let v = args
            .get(i + 1)
            .filter(|s| !s.starts_with("--"))
            .ok_or("xtask: --target 需要一个 triple 值（如 --target x86_64-pc-windows-msvc）")?;
        // edition 2024 起 set_var 为 unsafe：此处仍在 main 启动期单线程、未 spawn 任何
        // 线程，无并发读 env 的可能，安全。
        unsafe {
            env::set_var("OJ_XTASK_TARGET", v);
        }
    }
    let cmd = &args[1];
    let result: Result<(), String> = match cmd.as_str() {
        "bin" => build_bin(),
        "build" => {
            build_bin()?;
            for p in PLUGINS {
                build_and_copy(p)?;
            }
            copy_devkit()?;
            write_plugins_lock()?;
            Ok(())
        }
        "plugin" => {
            if args.len() < 3 {
                usage();
            }
            let name = &args[2];
            let do_check = args.iter().skip(3).any(|a| a == "--check");
            if do_check {
                check(name)
            } else {
                build_and_copy(name)
            }
        }
        "smoke" => {
            let bin = args
                .iter()
                .position(|a| a == "--bin")
                .and_then(|i| args.get(i + 1))
                .ok_or_else(|| "smoke requires --bin <path>".to_string())?;
            smoke(Path::new(bin))
        }
        "jdbc-drivers" => {
            // --dir 后缺值（含紧随另一 flag）→ 显式报错，不静默回落缺省目录。
            let dir = match args.iter().position(|a| a == "--dir") {
                Some(i) => {
                    let v = args
                        .get(i + 1)
                        .filter(|s| !s.starts_with("--"))
                        .ok_or("jdbc-drivers: --dir 需要一个路径值（如 --dir /tmp/oj-drivers）")?;
                    Some(PathBuf::from(v))
                }
                None => None,
            };
            jdbc_drivers(dir.as_deref())
        }
        _ => {
            usage();
        }
    };
    result.map_err(|e| format!("xtask error: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn given_target_triple_when_deriving_names_then_matches_platform_convention() {
        // 交叉编译命名按 target triple 推导（spec docs/2026-12-16-local-release-design.md
        // §4.1）：产物/插件名与目标平台的 loader 约定一致，而非编译期 host 平台。
        assert_eq!(exe_suffix("x86_64-pc-windows-msvc"), ".exe");
        assert_eq!(exe_suffix("aarch64-apple-darwin"), "");
        assert_eq!(exe_suffix("x86_64-unknown-linux-gnu"), "");
        assert_eq!(cdylib_ext("x86_64-pc-windows-msvc"), ".dll");
        assert_eq!(cdylib_ext("aarch64-apple-darwin"), ".dylib");
        assert_eq!(cdylib_ext("x86_64-unknown-linux-gnu"), ".so");
    }

    #[test]
    fn given_first_party_plugins_when_listed_then_covers_all_axes() {
        // 业务约定：13 个第一方插件 = es/db×3/blob/bus×2/kv/auth/mail/ldap/predict/xlsx-sheet。
        assert_eq!(PLUGINS.len(), 13);
        assert!(PLUGINS.contains(&"auth"));
        assert!(PLUGINS.contains(&"bus-kafka"));
        assert!(PLUGINS.contains(&"mail"));
        assert!(PLUGINS.contains(&"xlsx-sheet"));
    }

    #[test]
    fn given_jdbc_bundled_table_when_iterated_then_three_pinned_jars() {
        // REQ-A4 随包三件套：pinned 字面量（Maven Central 检索实证 2026-11-24）。
        // 升级任何一行必须同时改 docs/devkit/plugins/jdbc.md 矩阵表并重跑 smoke 腿。
        assert_eq!(
            JDBC_BUNDLED.len(),
            3,
            "bundled set is Trino+ClickHouse+Kyuubi only"
        );
        let names: Vec<_> = JDBC_BUNDLED.iter().map(|(n, _)| *n).collect();
        assert!(names.contains(&"trino-jdbc-484.jar"), "{names:?}");
        assert!(
            names.contains(&"clickhouse-jdbc-0.11.2-all-dependencies.jar"),
            "{names:?}"
        );
        assert!(
            names.contains(&"kyuubi-hive-jdbc-shaded-1.12.0.jar"),
            "{names:?}"
        );
        for (name, url) in JDBC_BUNDLED {
            assert!(
                url.rsplit('/').next() == Some(*name),
                "url must end with the pinned filename: {url} vs {name}"
            );
        }
    }

    #[test]
    fn given_jdbc_drivers_dir_when_resolved_then_matches_layout() {
        // 显式 --dir 原样；缺省 = bin/plugins/<host-triple>/jdbc/drivers/（发行布局同形）。
        let explicit = std::path::Path::new("/opt/oj/jdbc-drivers");
        assert_eq!(jdbc_drivers_dir(Some(explicit)), explicit.to_path_buf());
        let def = jdbc_drivers_dir(None);
        assert_eq!(
            def,
            bin_dir()
                .join("plugins")
                .join(host_triple())
                .join("jdbc")
                .join("drivers")
        );
    }

    #[test]
    fn given_host_rustc_when_triple_then_non_empty_and_matches_target_os() {
        let t = host_triple();
        assert!(!t.is_empty());
        if cfg!(target_os = "macos") {
            assert!(t.contains("apple"), "{t}");
        } else if cfg!(target_os = "windows") {
            assert!(t.contains("windows"), "{t}");
        }
    }

    #[test]
    fn given_artifact_and_file_names_when_resolved_then_platform_layout() {
        // 与 PluginLoader plugin_file_name 同形：存放名以 descriptor.name 命名，
        // 与 rustc 产物名（oj_<name>，- → _）解耦。
        if cfg!(target_os = "macos") {
            assert_eq!(build_artifact_name("kv-redis"), "liboj_kv_redis.dylib");
            assert_eq!(plugin_file_name("kv-redis"), "libkv-redis.dylib");
            assert_eq!(oj_exe_name(), "oj");
        } else if cfg!(target_os = "windows") {
            assert_eq!(build_artifact_name("kv-redis"), "oj_kv_redis.dll");
            assert_eq!(plugin_file_name("kv-redis"), "kv-redis.dll");
            assert_eq!(oj_exe_name(), "oj.exe");
        } else {
            assert_eq!(build_artifact_name("kv-redis"), "liboj_kv_redis.so");
            assert_eq!(plugin_file_name("kv-redis"), "libkv-redis.so");
            assert_eq!(oj_exe_name(), "oj");
        }
    }

    #[test]
    fn given_nested_tree_when_copy_dir_all_then_dirs_and_files_recursively_copied() {
        let src = std::env::temp_dir().join(format!("oj-xtask-cp-{}", std::process::id()));
        let dst = std::env::temp_dir().join(format!("oj-xtask-dst-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&dst);
        std::fs::create_dir_all(src.join("a/b")).unwrap();
        std::fs::write(src.join("a/one.txt"), "1").unwrap();
        std::fs::write(src.join("a/b/two.md"), "2").unwrap();
        copy_dir_all(&src, &dst).unwrap();
        assert_eq!(std::fs::read_to_string(dst.join("a/one.txt")).unwrap(), "1");
        assert_eq!(
            std::fs::read_to_string(dst.join("a/b/two.md")).unwrap(),
            "2"
        );
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&dst);
    }

    #[test]
    fn given_repo_docs_when_copy_devkit_then_bin_devkit_fresh_with_oidc_and_dts() {
        // 发行契约：devkit = docs/devkit 四件 + 两份 OIDC 手册 + sample/global.d.ts
        // + sample/types/oj-modules.d.ts（`#` 别名 ambient 兜底，须一并分发）。
        copy_devkit().unwrap();
        let dk = bin_dir().join("devkit");
        assert!(dk.join("global.d.ts").exists());
        assert!(dk.join("oj-modules.d.ts").exists());
        assert!(dk.join("oidc-integration.md").exists());
        assert!(dk.join("oidc-implementation.md").exists());
        assert!(dk.join("api-manual.md").exists());
        // 场景速查（照抄就能跑）随包分发；SKILL.md 工作流会引用它。
        assert!(dk.join("scenarios.md").exists());
        // SQL 构造器专题指引（v0.1.81 起）随包分发；api-manual「查询构造器」章指向它。
        assert!(dk.join("sql-builder-guide.md").exists());
        // oj test 测试专题指引随包分发；api-manual §9 与 SKILL 工作流指向它。
        assert!(dk.join("oj-test-guide.md").exists());
        // MCP 机器人对接指导手册随包分发（v0.1.130）；api-manual §14 与 README 索引指向它。
        assert!(dk.join("mcp-bot-guide.md").exists());
    }

    #[test]
    fn given_hidden_paths_when_hider_drops_then_originals_restored() {
        let dir = std::env::temp_dir().join(format!("oj-xtask-hide-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("bootstrap.js");
        let sub = dir.join("deno_x-0.1.0");
        std::fs::write(&file, "x").unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        {
            let _hider = SourceHider::new(vec![file.clone(), sub.clone()]).unwrap();
            assert!(!file.exists() && !sub.exists());
            assert!(bak_path(&file).exists() && bak_path(&sub).exists());
        }
        assert!(file.exists() && sub.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn given_leftover_backup_when_hider_new_then_recovered_before_hiding() {
        let dir = std::env::temp_dir().join(format!("oj-xtask-recover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("bootstrap.js");
        // 模拟上次中断：只剩 .oj-smoke-bak。
        std::fs::write(bak_path(&file), "x").unwrap();
        {
            let _hider = SourceHider::new(vec![file.clone()]).unwrap();
            assert!(!file.exists());
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "x");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 半途失败（第 2 个目标缺失）：第 1 个已隐藏的路径必须就地还原，
    /// 不能把仓库留在缺失状态（旧实现在此丢失 pairs，include_str 当场炸）。
    #[test]
    fn given_partial_failure_when_hider_new_errs_then_hidden_pairs_restored() {
        let dir = std::env::temp_dir().join(format!("oj-xtask-pfail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("bootstrap.js");
        std::fs::write(&good, "x").unwrap();
        let e = SourceHider::new(vec![good.clone(), dir.join("no-such-path")]).unwrap_err();
        assert!(e.contains("待隐藏路径不存在"), "{e}");
        // 已隐藏的第 1 个目标回到在场、bak 消失。
        assert_eq!(std::fs::read_to_string(&good).unwrap(), "x");
        assert!(!bak_path(&good).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 双份并存（上次中断于 hide 后、cargo 又重新解包出 orig）：孤儿 bak 必须被清掉，
    /// 否则 hide 的 rename 撞非空目录报 os error 66、smoke 永远过不去。
    #[test]
    fn given_orphan_bak_alongside_orig_when_hider_new_then_bak_dropped_and_hide_succeeds() {
        let dir = std::env::temp_dir().join(format!("oj-xtask-orphan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sub = dir.join("deno_x-0.1.0");
        // orig 完整（cargo 重新解包后的真相）+ 上次中断留下的孤儿 bak。
        std::fs::create_dir_all(sub.join("lib")).unwrap();
        std::fs::write(sub.join("lib/mod.js"), "orig").unwrap();
        let bak = bak_path(&sub);
        std::fs::create_dir_all(&bak).unwrap();
        std::fs::write(bak.join("stale.txt"), "old").unwrap();
        {
            let _hider = SourceHider::new(vec![sub.clone()]).unwrap();
            // 隐藏成功（没撞 os error 66）：orig 被换到 bak 位，孤儿内容不复存在。
            assert!(!sub.exists());
            assert!(bak.is_dir());
            assert_eq!(
                std::fs::read_to_string(bak.join("lib/mod.js")).unwrap(),
                "orig",
                "bak 应是当前 orig 的隐藏态，而非孤儿残留"
            );
        }
        // Drop 还原：orig 回到在场，bak 消失。
        assert!(sub.is_dir());
        assert_eq!(
            std::fs::read_to_string(sub.join("lib/mod.js")).unwrap(),
            "orig"
        );
        assert!(!bak.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn given_multiple_registry_candidates_when_find_crate_dir_then_first_sorted_hit_wins() {
        // 多个 registry 哈希目录都有同名 crate：取排序后第一个（曾取最后一个，选择不定）。
        let home = std::env::temp_dir().join(format!("oj-xtask-fcd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        for h in ["zzz-hash", "aaa-hash"] {
            let d = home.join("registry/src").join(h).join("fake-crate-9.9.9");
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("Cargo.toml"), "x").unwrap();
        }
        let want = home
            .join("registry/src")
            .join("aaa-hash")
            .join("fake-crate-9.9.9");
        assert_eq!(find_crate_dir(&home, "fake-crate", "9.9.9"), Some(want));
        // 版本未命中 → None。
        assert_eq!(find_crate_dir(&home, "fake-crate", "0.0.0"), None);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn given_bridge_jar_when_staged_then_jar_drivers_dir_and_readme_placed() {
        let base = std::env::temp_dir().join(format!("oj-xtask-jdbc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("oj-jdbc-bridge.jar");
        let dst = base.join("plugins/triple");
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::fs::write(&src, "jar-bytes").unwrap();
        stage_jdbc_bridge_at(&src, &dst).unwrap();
        assert_eq!(
            std::fs::read_to_string(dst.join("jdbc/oj-jdbc-bridge.jar")).unwrap(),
            "jar-bytes"
        );
        assert!(dst.join("jdbc/drivers").is_dir());
        assert!(dst.join("jdbc/drivers/README.md").is_file());
        // 缺 jar：清晰报错并指向 gradlew 构建（发行门禁，不静默跳过）。
        let e = stage_jdbc_bridge_at(&base.join("no-such.jar"), &dst).unwrap_err();
        assert!(e.contains("gradlew"), "{e}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
