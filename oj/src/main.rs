use oj::args::{self, Command};

/// 执行解析后的命令，返回进程退出码（0 成功 / 1 业务错误）。
pub async fn run_command(cmd: Command) -> i32 {
    // 数据操作（migrate/fixture/seed/test 的语句重放）走 tracing 记录：非 serve
    // 命令在此挂 stderr 订阅器；serve 命令由 serve::logging 装配（终端镜像 +
    // 落盘），不得抢 init（try_init 失败静默——重复 init 场景）。
    if !matches!(cmd, Command::Serve(_)) {
        // swc_timer=off：swc minifier 的逐 pass 计时事件（target=swc_timer）不面向用户。
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,swc_timer=off")),
            )
            .with_writer(std::io::stderr)
            .try_init();
    }
    match cmd {
        Command::Build(a) => match oj::build_cmd::run(&a).await {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("oj build: {e}");
                1
            }
        },
        Command::Serve(a) => match oj::serve_cmd::run(a).await {
            Ok(()) => 0,
            Err(e) => {
                let msg = format!("oj serve: {e}");
                // console 关闭时 fd 2 已被 tee 重定向，此行只落盘；再直写原终端，
                // 让启动失败的最终原因在屏幕上立即可见（console 开启时镜像已回显，补写会重复）。
                eprintln!("{msg}");
                serve::logging::echo_terminal(&msg);
                1
            }
        },
        Command::Test(cmd) => match cmd {
            oj::args::TestCmd::Run(a) => match oj::test_cmd::run(*a) {
                Ok(code) => code,
                Err(e) => {
                    eprintln!("oj test: {e}");
                    1
                }
            },
            oj::args::TestCmd::Fixture(a) => match oj::migrate_cmd::run_fixture(&a).await {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("oj test fixture: {e}");
                    1
                }
            },
        },
        Command::Migrate(a) => match oj::migrate_cmd::run_migrate(&a).await {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("oj migrate: {e}");
                1
            }
        },
        Command::SchemaDiff(a) => match oj::migrate_cmd::run_schema_diff(&a).await {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("oj schema diff: {e}");
                1
            }
        },
        Command::ConfigInit(a) => match oj::config_cmd::run_init(a).await {
            Ok(v) => {
                println!("{v}");
                0
            }
            Err(e) => {
                eprintln!("oj config init: {e}");
                1
            }
        },
        Command::ConfigExport(a) => match oj::config_cmd::run_export(a).await {
            Ok(text) => {
                println!("{text}");
                0
            }
            Err(e) => {
                eprintln!("oj config export: {e}");
                1
            }
        },
        Command::SecretKeygen(a) => match oj::secret_cmd::run_keygen(&a) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("oj secret keygen: {e}");
                1
            }
        },
        Command::SecretSeal(a) => match oj::secret_cmd::run_seal(&a) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("oj secret seal: {e}");
                1
            }
        },
        Command::SecretOpen(a) => match oj::secret_cmd::run_open(&a) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("oj secret open: {e}");
                1
            }
        },
        Command::Exec(a) => match oj::exec_cmd::run(a) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("oj exec: {e}");
                1
            }
        },
        // probe 的 Err = 用法错（未知探针名 / 非法 --format）→ exit 2（clap 参数
        // 错误语义，与契约退出码 0/1/3 错开；探针自身的 fail 走 Ok(1)）。
        Command::Probe(a) => match oj::probe_cmd::run(a) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("oj probe: {e}");
                2
            }
        },
        Command::OpenApi(a) => match oj::openapi_cmd::run(&a).await {
            Ok(code) => code,
            Err(e) => {
                eprintln!("oj openapi: {e}");
                1
            }
        },
        Command::Mcp(a) => match oj::mcp_cmd::run(&a).await {
            Ok(code) => code,
            Err(e) => {
                eprintln!("oj mcp: {e}");
                1
            }
        },
        Command::Info(a) => match oj::info_cmd::run(a.config.as_deref()).await {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("oj info: {e}");
                1
            }
        },
    }
}

#[tokio::main]
async fn main() {
    let code = run_command(args::parse_from(std::env::args_os())).await;
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    use oj::args::BuildArgs;
    use std::path::PathBuf;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "oj-main-{}-{}-{}",
            name,
            std::process::id(),
            std::sync::atomic::AtomicUsize::new(0)
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn build_ok_returns_zero() {
        let d = tmp("build-ok");
        std::fs::create_dir_all(d.join("src/u")).unwrap();
        std::fs::write(
            d.join("src/u/manifest.yaml"),
            "name: u\ndesc: d\nversion: 0.1.0\n",
        )
        .unwrap();
        std::fs::write(
            d.join("src/u/api.ts"),
            "export default { get() { json.ok({}); } };\n",
        )
        .unwrap();
        let a = BuildArgs {
            module: None,
            config: Some(d.join("config.yaml").display().to_string()),
            dir: d.join("src").display().to_string(),
            module_root: None,
            out: d.join("dist").display().to_string(),
            minify: true,
            check: false,
            bundle: false,
        };
        let code = run_command(Command::Build(a)).await;
        assert_eq!(code, 0);
        assert!(d.join("dist/u-0.1.0/api.js").is_file());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn build_missing_manifest_returns_one() {
        let d = tmp("build-err");
        std::fs::create_dir_all(d.join("src/foo")).unwrap();
        // foo 目录无 manifest.yaml → 构建失败。
        let a = BuildArgs {
            module: Some("foo".into()),
            config: Some(d.join("config.yaml").display().to_string()),
            dir: d.join("src").display().to_string(),
            module_root: None,
            out: d.join("dist").display().to_string(),
            minify: true,
            check: false,
            bundle: false,
        };
        let code = run_command(Command::Build(a)).await;
        assert_eq!(code, 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn server_missing_config_returns_one() {
        let code = run_command(Command::Serve(oj::args::ServeArgs {
            config: Some("no-such-config.yaml".into()),
            config_dir: None,
            base: None,
            api_path: None,
            module_root: None,
            app_path: Vec::new(),
            cert_path: None,
            key_path: None,
            console_log: false,
            daemon: false,
        }))
        .await;
        assert_eq!(code, 1);
    }
}
