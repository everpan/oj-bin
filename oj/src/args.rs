//! oj 命令行（clap derive）。子命令：serve / build / test / migrate / schema / secret /
//! exec / openapi / info。migrate 另支持 `--with-seed`（迁移完成后同批重放 seed.sql，
//! opt-in；见 `oj migrate --help`）。
//! 帮助 `oj --help` / `oj <cmd> --help`；空参打印帮助、非法参数报错均由 clap 退出（code 2）。
//! 所有命令的 `-c/--config` 均可省（v0.1.57）：缺省按 CWD 逐级向上 config.yaml →
//! $HOME/.oj/config.yaml 搜索，未找到用内置默认值；显式 -c 缺失仍报错。

use clap::{Parser, Subcommand};

/// server 子命令参数。
#[derive(Debug, Clone, Default)]
pub struct ServeArgs {
    pub config: Option<String>,
    /// `--config-dir`：DSN 配置模式下覆盖 `OJ_CONFIG_DIR` 与 CWD 的配置基准目录。
    pub config_dir: Option<std::path::PathBuf>,
    /// None → 用 config 的 server.base（默认 /v1/api）。
    pub base: Option<String>,
    /// 后端 API 目录（src 源码树或 oj build 产物 dist），相对 CWD；模式按目录内容
    /// 自动判定。None → server 不开 API 功能（须配置静态站点，否则拒绝启动）。
    pub api_path: Option<String>,
    /// 源码树根（`--module-root`）：Some = 在其子树内递归发现模块（模块名取
    /// `manifest.yaml` 的 name）；None = 今日语义（`-d`/`--api-path` 首层子目录 = 模块根）。
    pub module_root: Option<String>,
    /// 静态站点目录（相对 CWD）；可重复（v0.1.27）。裸 `dir` = 覆盖 config 的主站点
    /// server.app_path（至多一次）；`prefix=dir` = 覆盖/新增 server.static_sites 中
    /// 该前缀的条目（CLI 优先）。
    pub app_path: Vec<String>,
    /// JWS 证书路径；Some 覆盖 config 的 server.certificate_path。
    pub cert_path: Option<String>,
    /// PEM 公钥路径；Some 覆盖 config 的 server.public_key_path。
    pub key_path: Option<String>,
    /// `--console-log`：true → 打开终端输出（默认关闭，只落盘）。
    /// 打开 config 的 server.console_log 之外的另一条通路（两者为「或」）。
    pub console_log: bool,
    /// `--daemon`：true → 后台运行：re-exec 自身脱离终端
    /// （unix setsid / windows DETACHED_PROCESS，stdio 重定向空设备），
    /// 父进程打印子 pid 后即退出。
    pub daemon: bool,
}

/// test 子命令参数（L1：进程内真实运行时跑 *.test.ts）。
pub struct TestArgs {
    pub config: Option<String>,
    /// None → 用 config 的 server.base（默认 /v1/api）。
    pub base: Option<String>,
    /// 选择挂载（v0.1.58 `--site <prefix>`）：命中 api 挂载 → 用其目录与前缀；
    /// 命中 web 挂载 → Err 并列出全部 api prefix；与 `-d`/`-b` 互斥。
    pub site: Option<String>,
    /// None → 默认目录（自 config 同级向上逐级搜：每层 src 优先、dist 次之）；模式按目录内容自动判定。
    pub dir: Option<String>,
    /// 源码树根（`--module-root`）：Some = 在其子树内递归发现模块（模块名取
    /// `manifest.yaml` 的 name）；None = 今日语义（`-d`/`--api-path` 首层子目录 = 模块根）。
    pub module_root: Option<String>,
    /// 测试用例目录：绝对路径原样；相对 → 相对 config_dir（项目根）。默认 "tests"。
    pub tests: Option<String>,
    /// 报告格式：human（默认，可读摘要）/ tap / junit / json，便于 CI 统一收口。
    pub format: Option<String>,
    /// 报告输出文件；省略则打到 stdout。machine 格式（tap/junit/json）配合此旗标落盘。
    pub output: Option<String>,
    /// 测试库：字面 "default" 的库调用改指向该库（默认取 config 的 `db.test`；
    /// 迁移/seed/fixtures 一并跟随，防测试写在开发库上）。未声明的库名 fail-fast。
    pub db: Option<String>,
    /// redis 命名 profile（config.redis 段）选为默认源；缺省 default；未声明 fail-fast。
    pub redis: Option<String>,
    /// blob 命名 profile（config.blob.backends 段）选为默认源；缺省 default；未声明 fail-fast。
    pub blob: Option<String>,
    /// es 命名 profile（config.es 段）选为默认源；缺省 default；未声明 fail-fast。
    pub es: Option<String>,
    /// broker 命名 profile（config.broker 段）选为默认源；缺省 default；未声明 fail-fast。
    pub broker: Option<String>,
    /// kafka 命名 profile（config.kafkas 段）选为默认源；缺省 default；未声明 fail-fast。
    pub kafka: Option<String>,
    /// rabbit 命名 profile（config.rabbits 段）选为默认源；缺省 default；未声明 fail-fast。
    pub rabbit: Option<String>,
    /// 把测试请求标记为匿名（等同生产 anonymous_paths 命中），让公开面 handler
    /// （走 `db.asTenant`）在 `oj test` 下可测。
    pub anonymous: bool,
}

/// `oj test` 的子命令：直接 `oj test` 跑用例；`oj test fixture` 灌演示数据。
pub enum TestCmd {
    /// 跑 *.test.ts（L1：进程内真实运行时）。
    Run(Box<TestArgs>),
    /// 灌入模块 fixtures/ 演示数据（dev/test 用；不进 release 产物、不随启动重放）。
    Fixture(FixtureArgs),
}

/// `oj build [module] [-d src] [-o dist] [--no-minify] [--check]`（src → dist，生成 routes.js）。
pub struct BuildArgs {
    pub module: Option<String>,
    /// 配置文件（读 tasks.dir 决定镜像目录名；缺文件回落默认 "tasks"）。
    pub config: Option<String>,
    pub dir: String,
    /// 源码树根（`--module-root`）：Some = 在其子树内递归发现模块（模块名取
    /// `manifest.yaml` 的 name）；None = 今日语义（`-d`/`--api-path` 首层子目录 = 模块根）。
    pub module_root: Option<String>,
    pub out: String,
    /// 转译产物 minify（swc 全量压缩 + 函数内局部变量名混淆）。默认开；
    /// `--no-minify` 排障逃生门（多行可读产物）。
    pub minify: bool,
    /// 只跑结构检查（S001–S008）不落盘（§5.2 CI 门禁 / 本地快查）。
    pub check: bool,
    /// 打包 dist 根为「内容寻址 tarball」：整目录（manifests.yaml + 各 `module-version/`
    /// 子目录）以空前缀打成 `<out>/<name>.tgz`，并打印其 sha256，供 `mounts[].api = URL`
    /// 远程挂载（声明 sha256 完整性锚）。仅当 `-o dist` 已存在 manifests.yaml 时有意义。
    pub bundle: bool,
}

/// `oj openapi [-c config] [-d dir] [--base B] [--check] [-o out.json]`：
/// 从路由表（dev 内省 .route / release 读 dist/routes.js）生成 OpenAPI 3.1；
/// `--check` 把生成物与已提交 openapi.json 比对，不一致非零退出（CI 漂移门禁）。
/// 与 `TestArgs`/`MigrateArgs` 同构：本结构体为纯数据，clap 属性在 `Commands::OpenApi` 变体上。
pub struct OpenApiArgs {
    /// 配置文件路径（db/插件/路由前缀来源）；缺省自动搜索
    pub config: Option<String>,
    /// 选择挂载（v0.1.58 `--site <prefix>`）；与 `-d`/`-b` 互斥
    pub site: Option<String>,
    /// 服务目录（api 根：src 或 dist）；模式自动判定；缺省自 config 逐级搜 src 优先
    pub dir: Option<String>,
    /// 源码树根（`--module-root`）：Some = 在其子树内递归发现模块（模块名取
    /// `manifest.yaml` 的 name）；None = 今日语义（`-d`/`--api-path` 首层子目录 = 模块根）。
    pub module_root: Option<String>,
    /// API 基础路由前缀；缺省用第一条 api 挂载的 prefix（默认 /v1/api）
    pub base: Option<String>,
    /// 只校验漂移：生成物与已提交 openapi.json 比对，不一致非零退出（CI 门禁）
    pub check: bool,
    /// 输出文件；省略则写 stdout。`--check` 时作为待比对文件，缺省 `<dir>/openapi.json`
    pub out: Option<String>,
}

/// `oj mcp [-c config] [-d dir] [--base B] [-o mcp/mcp-server.js]`：
/// 离线生成**零依赖** Node.js stdio MCP server（线路 A；spec 2026-10-30）。
/// 与 `OpenApiArgs` 同构（无 `--check`——生成物是自包含 JS，漂移由 spec_hash 标注）。
pub struct McpArgs {
    /// 配置文件路径（租户头名来源；db/路由前缀来源）；缺省自动搜索
    pub config: Option<String>,
    /// 选择挂载（挂载 prefix，如 /v2）：命中 api 挂载 → 用其目录与前缀；与 -d/-b 互斥
    pub site: Option<String>,
    /// 服务目录（api 根：src 或 dist）；模式自动判定；缺省自 config 逐级搜 src 优先
    pub dir: Option<String>,
    /// 源码树根（`--module-root`）：Some = 在其子树内递归发现模块；None = 平铺语义
    pub module_root: Option<String>,
    /// API 基础路由前缀；缺省用第一条 api 挂载的 prefix（默认 /v1/api）
    pub base: Option<String>,
    /// 输出文件；缺省 `mcp/mcp-server.js`（相对当前目录）
    pub out: Option<String>,
    /// 覆盖 `server.mcp.expose`（flat/grouped/routed）；缺省跟随 config
    pub expose: Option<serve::mcp::ExposeMode>,
}

/// `--expose` 值解析（词表与 config serde 同：lowercase 三值）。
fn parse_expose(s: &str) -> Result<serve::mcp::ExposeMode, String> {
    match s {
        "flat" => Ok(serve::mcp::ExposeMode::Flat),
        "grouped" => Ok(serve::mcp::ExposeMode::Grouped),
        "routed" => Ok(serve::mcp::ExposeMode::Routed),
        other => Err(format!(
            "invalid expose mode: {other} (expected flat|grouped|routed)"
        )),
    }
}
pub struct MigrateArgs {
    pub config: Option<String>,
    /// 选择挂载（v0.1.58 `--site <prefix>`）；与 `-d` 互斥。
    pub site: Option<String>,
    /// None → 默认目录（自 config 同级向上逐级搜：每层 src 优先、dist 次之）；模式按目录内容自动判定。
    pub dir: Option<String>,
    /// 源码树根（`--module-root`）：Some = 在其子树内递归发现模块（模块名取
    /// `manifest.yaml` 的 name）；None = 今日语义（`-d`/`--api-path` 首层子目录 = 模块根）。
    pub module_root: Option<String>,
    /// 存量库接入门：全部迁移记为已应用而不执行（P0 建过表的库，Q5）。
    pub baseline: bool,
    /// `--with-seed`（v0.1.125）：迁移完成后对**同一批模块**同批重放 seed.sql
    /// （opt-in，缺省关；与 `--baseline` 互斥）。seed 失败 → 整条命令非零退出。
    pub with_seed: bool,
    /// 只迁移指定模块。裸模块名精确匹配（现状）；未命中时按 dist 版本目录名
    /// `<module>-<version>` 定向（dev 树目录名即裸名，版本目录定向仅 dist 有意义）。
    pub module: Option<String>,
    /// 目标库：config `db:` 段的 profile 名（None → "default"）。未声明的库名 fail-fast。
    pub db: Option<String>,
    /// 输出格式（v0.1.75）：`json` = stdout 输出一行 `{"results":[...]}`（安装器
    /// 经 exec.run 消费；错误统一脱敏，任一模块失败退出码非 0 但 json 仍完整）；
    /// 缺省/`human` = 人读格式（不变）。
    pub format: Option<String>,
}

/// `oj test fixture [-c config] [-d dir] [--db name] [--module M]`。
pub struct FixtureArgs {
    pub config: Option<String>,
    /// 选择挂载（v0.1.58 `--site <prefix>`）；与 `-d` 互斥。
    pub site: Option<String>,
    pub dir: Option<String>,
    /// 源码树根（`--module-root`）：Some = 在其子树内递归发现模块（模块名取
    /// `manifest.yaml` 的 name）；None = 今日语义（`-d`/`--api-path` 首层子目录 = 模块根）。
    pub module_root: Option<String>,
    /// 只灌指定模块。
    pub module: Option<String>,
    /// 目标库：config `db:` 段的 profile 名（None → "default"）。未声明的库名 fail-fast。
    pub db: Option<String>,
}

/// `oj secret keygen` 的密钥算法族（v0.1.80）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum SecretKeygenAlg {
    /// X25519 密封密钥对（默认；`secrets-*.pem`，供 `seal`/`open` 的 `ENC[...]` 信封）。
    X25519,
    /// Ed25519 签名密钥对（`ed25519-*`，供 `crypto.verifyEd25519` / bundle 签名校验的作者侧）。
    Ed25519,
}

/// `oj secret keygen [--out-dir D] [--force] [--alg x25519|ed25519]`。
/// X25519（默认）= 密封密钥对（唯一信封算法）；Ed25519 = 签名密钥对（与密封互不可用）。
pub struct SecretKeygenArgs {
    /// 输出目录：`<dir>/secrets-private.pem` 与 `<dir>/secrets-public.pem`。
    pub out_dir: String,
    /// 覆盖已存在文件（默认拒绝，防误删在用私钥）。
    pub force: bool,
    /// 密钥算法族（缺省 x25519，行为零变化）。
    pub alg: SecretKeygenAlg,
}

/// `oj secret seal [-k pub.pem] [VALUE]`：把明文封成 `ENC[...]`（无 VALUE 时读 stdin）。
pub struct SecretSealArgs {
    /// 公钥 PEM 路径；None → 取 `-c` 配置的 `secrets.public_key_path`。
    pub key: Option<String>,
    /// 配置文件（只取 `secrets.public_key_path`，不解密整份配置）。
    pub config: Option<String>,
    /// 明文；None → 读 stdin（推荐：命令行参数会进 shell history / `ps`）。
    pub value: Option<String>,
}

/// `oj secret open [-k priv.pem] [VALUE]`：解出 `ENC[...]` 的明文（排障用）。
pub struct SecretOpenArgs {
    /// 私钥 PEM 路径；None → 走 `OJ_SECRET_KEY` / `OJ_SECRET_KEY_FILE` / `-c` 配置的
    /// `secrets.private_key_path`。
    pub key: Option<String>,
    pub config: Option<String>,
    /// 密文；None → 读 stdin。
    pub value: Option<String>,
}

/// 解析结果（错误/帮助/空参由 clap 处理，不会走到这里）。
pub enum Command {
    Serve(ServeArgs),
    Build(BuildArgs),
    Test(TestCmd),
    Migrate(MigrateArgs),
    SchemaDiff(SchemaDiffArgs),
    Exec(ExecArgs),
    Probe(ProbeArgs),
    ConfigInit(crate::config_cmd::ConfigInitArgs),
    ConfigExport(crate::config_cmd::ConfigExportArgs),
    SecretKeygen(SecretKeygenArgs),
    SecretSeal(SecretSealArgs),
    SecretOpen(SecretOpenArgs),
    OpenApi(OpenApiArgs),
    Mcp(McpArgs),
    Info(InfoArgs),
}

/// `oj info [-c config]`：phpinfo 风格诊断（版本/ABI/插件/后端注册/配置段，值不出）。
pub struct InfoArgs {
    /// 配置文件路径（缺省自动搜索）
    pub config: Option<String>,
}

/// `oj schema diff [-c config] [-d dir] [--db name]`：声明 vs 实库只读对账（D001/D002，§5.1）。
pub struct SchemaDiffArgs {
    pub config: Option<String>,
    /// None → 默认目录（自 config 同级向上逐级搜：每层 src 优先、dist 次之）；模式按目录内容自动判定。
    pub dir: Option<String>,
    /// 源码树根（`--module-root`）：Some = 在其子树内递归发现模块（模块名取
    /// `manifest.yaml` 的 name）；None = 今日语义（`-d`/`--api-path` 首层子目录 = 模块根）。
    pub module_root: Option<String>,
    /// 目标库：config `db:` 段的 profile 名（None → "default"）。未声明的库名 fail-fast。
    pub db: Option<String>,
}

/// `oj exec [-c config] [-d dir] [--db name] [--log-file path] (file | -e code | --repl) [args...]`：
/// 直接执行 ts/js 脚本（完整注入后端全局；console/log 输出按通道分离，
/// --log-file 双写落盘）。`file` / `-e/--code` / `--repl` 三选一、互斥：
/// 文件 / 内联代码 / 交互式 REPL；三者缺省（裸 `oj exec`，v0.1.55）= 进 REPL。
pub struct ExecArgs {
    pub file: Option<String>,
    /// 直接执行的内联代码（TypeScript 语法；JS 子集亦合法）。与 `file` / `--repl` 互斥。
    pub code: Option<String>,
    /// 进入交互式 REPL（逐行读 stdin 求值）。与 `file` / `--code` 互斥。
    pub repl: bool,
    pub config: Option<String>,
    /// 选择挂载（v0.1.58 `--site <prefix>`）；与 `-d` 互斥。
    pub site: Option<String>,
    pub dir: Option<String>,
    /// 源码树根（`--module-root`）：Some = 在其子树内递归发现模块（模块名取
    /// `manifest.yaml` 的 name）；None = 今日语义（`-d`/`--api-path` 首层子目录 = 模块根）。
    pub module_root: Option<String>,
    pub db: Option<String>,
    /// redis 命名 profile（config.redis 段）选为默认源；缺省 default；未声明 fail-fast。
    pub redis: Option<String>,
    /// blob 命名 profile（config.blob.backends 段）选为默认源；缺省 default；未声明 fail-fast。
    pub blob: Option<String>,
    /// es 命名 profile（config.es 段）选为默认源；缺省 default；未声明 fail-fast。
    pub es: Option<String>,
    /// broker 命名 profile（config.broker 段）选为默认源；缺省 default；未声明 fail-fast。
    pub broker: Option<String>,
    /// kafka 命名 profile（config.kafkas 段）选为默认源；缺省 default；未声明 fail-fast。
    pub kafka: Option<String>,
    /// rabbit 命名 profile（config.rabbits 段）选为默认源；缺省 default；未声明 fail-fast。
    pub rabbit: Option<String>,
    pub log_file: Option<String>,
    pub args: Vec<String>,
}

/// `oj probe runtime [...]`（REQ-U8，v0.1.149 P0）：运行期能力探针，CI/发布门禁。
/// 前六探针裸跑（无 config、无插件、无后端，InMemory make）；cdp 无 config 自动
/// 探测系统 Chrome，无 Chrome → skip。
pub struct ProbeArgs {
    /// 探针名（bundle|worker|budget|nodecompat|wasm|channel|cdp）；空 = 全量七个
    /// （registry 顺序）。
    pub probes: Vec<String>,
    /// 输出格式：human（默认，人读行）/ json（stdout 单行，CI 消费；键名冻结）。
    pub format: Option<String>,
    /// skip 豁免名单：列出的探针 skip 不再触发退出码 3（环境依赖探针用——cdp
    /// 无 Chrome 机器上传 `--allow-missing cdp` 后不挡 CI 门禁）。
    pub allow_missing: Vec<String>,
}

/// `oj probe <sub>`：现有仅 runtime（运行期能力探针）。
#[derive(Debug, Subcommand)]
pub enum ProbeCmd {
    /// 跑运行期能力探针；退出码 0=全过 / 1=任一 fail / 3=任一未豁免 skip。
    Runtime {
        /// 探针名（bundle|worker|budget|nodecompat|wasm|channel|cdp）；缺省 = 全量七个
        probes: Vec<String>,
        /// 输出格式：human（默认）/ json（stdout 单行）
        #[arg(long)]
        format: Option<String>,
        /// skip 豁免名单（可重复）；列出的探针 skip 不触发退出码 3
        #[arg(long = "allow-missing")]
        allow_missing: Vec<String>,
    },
}

/// oj：目录镜像路由的 JS 服务与构建 CLI。
#[derive(Debug, Parser)]
#[command(
    name = "oj",
    version,
    arg_required_else_help = true,
    help_template = "\
{before-help}{name} {version}
{about-with-newline}
{usage-heading} {usage}

{all-args}{after-help}"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// 启动 HTTP 服务（目录镜像路由 + app_path 静态兜底）
    #[command(arg_required_else_help = true)]
    Serve {
        /// 配置文件路径（缺省自动搜索：CWD 逐级向上 config.yaml，兜底 $HOME/.oj/config.yaml；
        /// 未找到用内置默认值——纯静态 serve / 无后端 exec 等场景无需配置）
        #[arg(short, long)]
        config: Option<String>,
        /// DSN 配置模式下的配置基准目录（优先于 OJ_CONFIG_DIR 与 CWD）
        #[arg(long = "config-dir")]
        config_dir: Option<std::path::PathBuf>,
        /// API 基础路由前缀；缺省用 config 的 server.base（默认 /v1/api）
        #[arg(short, long)]
        base: Option<String>,
        /// 后端 API 目录（src 源码树或 oj build 产物 dist），相对 CWD；
        /// 模式自动判定（含 manifests.yaml → release/js，否则 dev/ts）。
        /// 缺省（server）：不开 API 功能 —— 未指定 --api-path 且未配置
        /// 静态站点（server.app_path / --app-path）则拒绝启动。
        #[arg(long = "api-path")]
        api_path: Option<String>,
        /// 源码树根（v0.1.85）：在该目录的子树内**递归**找 `manifest.yaml`，命中即停；
        /// 后端模块名取 `manifest.yaml` 的 `name`（目录名只作定位，不参与身份）。
        /// 与 `-d` 互斥——两者都是「源码树根」，同时给即报错。
        #[arg(long = "module-root", conflicts_with = "api_path")]
        module_root: Option<String>,
        /// 静态站点目录（相对 CWD；可重复，v0.1.27）：裸 `dir` 覆盖 config 的
        /// server.app_path（至多一次）；`prefix=dir`（如 `--app-path /docs=dist/docs`）
        /// 覆盖/新增 server.static_sites 中该前缀的条目（CLI 优先于 config）。
        #[arg(long = "app-path")]
        app_path: Vec<String>,
        /// JWS 证书路径（覆盖 config 的 server.certificate_path）
        #[arg(long)]
        cert_path: Option<String>,
        /// PEM 公钥路径（覆盖 config 的 server.public_key_path）
        #[arg(long)]
        key_path: Option<String>,
        /// 打开终端输出；**默认关闭**（只落盘至 server.logs_dir）。
        /// 非 unix 平台无落盘，终端输出强制保留。
        #[arg(long = "console-log")]
        console_log: bool,
        /// 后台运行：脱离终端（unix setsid / windows DETACHED_PROCESS），
        /// stdio 重定向空设备；日志照常落 server.logs_dir，
        /// 父进程打印子 pid 后退出。
        #[arg(long = "daemon")]
        daemon: bool,
    },
    /// 构建模块产物（src → dist：版本目录 / routes.js / tgz）
    Build {
        /// 目标模块名（src 首层子目录）；省略 = 全部模块
        module: Option<String>,
        /// 配置文件（读 tasks.dir 决定镜像目录名；缺省自动搜索，未找到回落默认 "tasks"）
        #[arg(short, long)]
        config: Option<String>,
        /// 源码目录
        #[arg(short, long, default_value = "src")]
        dir: String,
        /// 源码树根（v0.1.85）：在该目录的子树内**递归**找 `manifest.yaml`，命中即停；
        /// 后端模块名取 `manifest.yaml` 的 `name`（目录名只作定位，不参与身份）。
        /// 与 `-d` 互斥——两者都是「源码树根」，同时给即报错。
        #[arg(long = "module-root", conflicts_with = "dir")]
        module_root: Option<String>,
        /// 产物目录
        #[arg(short, long, default_value = "dist")]
        out: String,
        /// 产物不 minify（默认 minify；排障逃生门，得到多行可读产物）
        #[arg(long)]
        no_minify: bool,
        /// 只跑结构检查（S001–S008），不写任何产物（CI 门禁）
        #[arg(long)]
        check: bool,
        /// 打包 dist 根为内容寻址 tarball（空前缀根 = manifests.yaml + module-version/），
        /// 输出 <out>/<name>.tgz 并打印 sha256，供 mounts[].api = URL 远程挂载
        #[arg(long)]
        bundle: bool,
    },
    /// 应用模块迁移到最新（migrations/*.sql → 目标库；部署 = build && migrate && serve）
    Migrate {
        /// 配置文件路径（缺省自动搜索：CWD 逐级向上 config.yaml，兜底 $HOME/.oj/config.yaml）
        #[arg(short, long)]
        config: Option<String>,
        /// 选择挂载（挂载 prefix，如 /v2）：命中 api 挂载 → 用其目录；与 -d 互斥
        #[arg(long = "site")]
        site: Option<String>,
        /// 服务目录（模式自动判定）；缺省自 config 同级向上逐级搜，src 优先、dist 次之
        #[arg(short, long)]
        dir: Option<String>,
        /// 源码树根（v0.1.85）：在该目录的子树内**递归**找 `manifest.yaml`，命中即停；
        /// 后端模块名取 `manifest.yaml` 的 `name`（目录名只作定位，不参与身份）。
        /// 与 `-d` 互斥——两者都是「源码树根」，同时给即报错。
        #[arg(long = "module-root", conflicts_with = "dir")]
        module_root: Option<String>,
        /// 目标库（整轮）：config `db:` 段的 profile 名，缺省 default；未声明即 fail-fast
        #[arg(long)]
        db: Option<String>,
        /// 存量库接入门：≤head 的迁移全部记为已应用而不执行（P0 建过表的库）
        #[arg(long)]
        baseline: bool,
        /// 迁移完成后对同一批模块同批重放 seed.sql（opt-in，缺省关；与 --baseline 互斥）。
        /// seed 失败 → 整条命令非零退出（安装器以 exit code 为成败真源）
        #[arg(long = "with-seed", conflicts_with = "baseline")]
        with_seed: bool,
        /// 只迁移指定模块（裸模块名 / dist 版本目录名 `<module>-<version>`）
        module: Option<String>,
        /// 输出格式：`json`（stdout 一行 `{"results":[...]}`，错误脱敏）；
        /// 缺省人读
        #[arg(long)]
        format: Option<String>,
    },
    /// 进程内真实运行时跑 *.test.ts；`oj test fixture` 灌演示数据。
    Test {
        /// 配置文件路径（缺省自动搜索：CWD 逐级向上 config.yaml，兜底 $HOME/.oj/config.yaml）
        #[arg(short, long)]
        config: Option<String>,
        /// API 基础路由前缀；缺省用第一条 api 挂载的 prefix（默认 /v1/api）
        #[arg(short, long)]
        base: Option<String>,
        /// 选择挂载（挂载 prefix，如 /v2）：命中 api 挂载 → 用其目录与前缀；
        /// 命中 web 挂载 → 报错并列出全部 api prefix；与 -d/-b 互斥
        #[arg(long = "site")]
        site: Option<String>,
        /// 服务目录（模式自动判定）；缺省自 config 同级向上逐级搜，src 优先、dist 次之
        #[arg(short, long)]
        dir: Option<String>,
        /// 源码树根（v0.1.85）：在该目录的子树内**递归**找 `manifest.yaml`，命中即停；
        /// 后端模块名取 `manifest.yaml` 的 `name`（目录名只作定位，不参与身份）。
        /// 与 `-d` 互斥——两者都是「源码树根」，同时给即报错。
        #[arg(long = "module-root", conflicts_with = "dir")]
        module_root: Option<String>,
        /// 测试用例目录（默认 tests）；相对 config_dir（项目根）
        #[arg(short, long)]
        tests: Option<String>,
        /// 报告格式：human（默认）/ tap / junit / json（CI 兼容）
        #[arg(long)]
        format: Option<String>,
        /// 报告落盘文件；省略则打印到 stdout
        #[arg(long)]
        output: Option<String>,
        /// 测试库名（默认取 config 的 db.test）：字面 "default" 调用重定向到该库，迁移/seed 跟随
        #[arg(long)]
        db: Option<String>,
        /// redis 命名 profile（config.redis 段）选为默认源；
        /// 缺省 default；未声明 fail-fast。
        #[arg(long)]
        redis: Option<String>,
        /// blob 命名 profile（config.blob.backends 段）选为默认源；
        /// 缺省 default；未声明 fail-fast。
        #[arg(long)]
        blob: Option<String>,
        /// es 命名 profile（config.es 段）选为默认源；
        /// 缺省 default；未声明 fail-fast。
        #[arg(long)]
        es: Option<String>,
        /// broker 命名 profile（config.broker 段）选为默认源；
        /// 缺省 default；未声明 fail-fast。
        #[arg(long)]
        broker: Option<String>,
        /// kafka 命名 profile（config.kafkas 段）选为默认源；
        /// 缺省 default；未声明 fail-fast。
        #[arg(long)]
        kafka: Option<String>,
        /// rabbit 命名 profile（config.rabbits 段）选为默认源；
        /// 缺省 default；未声明 fail-fast。
        #[arg(long)]
        rabbit: Option<String>,
        /// 把测试请求标记为匿名（等同 anonymous_paths 命中），供公开面 handler（db.asTenant）在测试中授信
        #[arg(long)]
        anonymous: bool,
        /// 子命令：省略 → 跑用例；`fixture` → 灌演示数据
        #[command(subcommand)]
        command: Option<TestSub>,
    },
    /// 声明式 schema 运维
    Schema {
        #[command(subcommand)]
        command: SchemaCmd,
    },
    /// 配置凭据密封（config 里的 `ENC[...]`）：keygen / seal / open
    Secret {
        #[command(subcommand)]
        command: SecretCmd,
    },
    /// 管理 DSN 模式下的 `_oj_config` 配置表（离线初始化 / 导出备份）
    Config {
        #[command(subcommand)]
        command: ConfigCmd,
    },
    /// 运行期能力探针（REQ-U8）：bundle/worker/budget/nodecompat/wasm/channel/cdp，CI 门禁用
    Probe {
        #[command(subcommand)]
        command: ProbeCmd,
    },
    /// 直接执行 ts/js 脚本（注入后端全局；file / -e / --repl 三选一，缺省进 REPL）。
    #[command(group(clap::ArgGroup::new("exec_src").multiple(false)))]
    Exec {
        /// 脚本文件路径（.ts/.js）；与 --code / --repl 互斥
        #[arg(group = "exec_src")]
        file: Option<String>,
        /// 直接执行的内联代码（TypeScript 语法；JS 子集亦合法）；与 file / --repl 互斥
        #[arg(short = 'e', long = "code", group = "exec_src")]
        code: Option<String>,
        /// 进入交互式 REPL（逐行读 stdin 求值，后端全局可用）；与 file / --code 互斥
        #[arg(long = "repl", group = "exec_src")]
        repl: bool,
        /// 配置文件路径（缺省自动搜索；未找到用内置默认值——纯计算脚本无需配置）
        #[arg(short, long)]
        config: Option<String>,
        /// 选择挂载（挂载 prefix，如 /v2）：命中 api 挂载 → 用其目录；与 -d 互斥
        #[arg(long = "site")]
        site: Option<String>,
        /// 服务目录（schema 白名单来源）；缺省自动探测（src 优先 dist 次之）
        #[arg(short, long)]
        dir: Option<String>,
        /// 源码树根（v0.1.85）：在该目录的子树内**递归**找 `manifest.yaml`，命中即停；
        /// 后端模块名取 `manifest.yaml` 的 `name`（目录名只作定位，不参与身份）。
        /// 与 `-d` 互斥——两者都是「源码树根」，同时给即报错。
        #[arg(long = "module-root", conflicts_with = "dir")]
        module_root: Option<String>,
        /// 字面 "default" 的库调用重定向到该库（未声明即 fail-fast）
        #[arg(long)]
        db: Option<String>,
        /// redis 命名 profile（config.redis 段）选为默认源；
        /// 缺省 default；未声明 fail-fast。
        #[arg(long)]
        redis: Option<String>,
        /// blob 命名 profile（config.blob.backends 段）选为默认源；
        /// 缺省 default；未声明 fail-fast。
        #[arg(long)]
        blob: Option<String>,
        /// es 命名 profile（config.es 段）选为默认源；
        /// 缺省 default；未声明 fail-fast。
        #[arg(long)]
        es: Option<String>,
        /// broker 命名 profile（config.broker 段）选为默认源；
        /// 缺省 default；未声明 fail-fast。
        #[arg(long)]
        broker: Option<String>,
        /// kafka 命名 profile（config.kafkas 段）选为默认源；
        /// 缺省 default；未声明 fail-fast。
        #[arg(long)]
        kafka: Option<String>,
        /// rabbit 命名 profile（config.rabbits 段）选为默认源；
        /// 缺省 default；未声明 fail-fast。
        #[arg(long)]
        rabbit: Option<String>,
        /// 日志同时落盘 JSONL（终端照出；打开失败仅告警不中断）
        #[arg(long = "log-file")]
        log_file: Option<String>,
        /// 传给脚本的参数（`--` 之后原样注入 globalThis.args）
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// 从路由表生成 OpenAPI 3.1；`--check` 比对已提交 openapi.json 检测漂移（CI 门禁）
    #[command(name = "openapi")]
    OpenApi {
        /// 配置文件路径（db/插件/路由前缀来源）；缺省自动搜索，未找到用内置默认值
        #[arg(short, long)]
        config: Option<String>,
        /// 选择挂载（挂载 prefix，如 /v2）：命中 api 挂载 → 用其目录与前缀；与 -d/-b 互斥
        #[arg(long = "site")]
        site: Option<String>,
        /// 服务目录（api 根：src 或 dist）；模式自动判定；缺省自 config 逐级搜 src 优先
        #[arg(short, long)]
        dir: Option<String>,
        /// 源码树根（v0.1.85）：在该目录的子树内**递归**找 `manifest.yaml`，命中即停；
        /// 后端模块名取 `manifest.yaml` 的 `name`（目录名只作定位，不参与身份）。
        /// 与 `-d` 互斥——两者都是「源码树根」，同时给即报错。
        #[arg(long = "module-root", conflicts_with = "dir")]
        module_root: Option<String>,
        /// API 基础路由前缀；缺省用第一条 api 挂载的 prefix（默认 /v1/api）
        #[arg(short, long)]
        base: Option<String>,
        /// 只校验漂移：生成物与已提交 openapi.json 比对，不一致非零退出（CI 门禁）
        #[arg(long)]
        check: bool,
        /// 输出文件；省略则写 stdout。`--check` 时作为待比对文件，缺省 `<dir>/openapi.json`
        #[arg(short, long)]
        out: Option<String>,
    },
    /// 离线生成零依赖 Node.js stdio MCP server（方法集 initialize/ping/tools/list/tools/call）
    #[command(name = "mcp")]
    Mcp {
        /// 配置文件路径（租户头名来源；db/路由前缀来源）；缺省自动搜索
        #[arg(short, long)]
        config: Option<String>,
        /// 选择挂载（挂载 prefix，如 /v2）：命中 api 挂载 → 用其目录与前缀；与 -d/-b 互斥
        #[arg(long = "site")]
        site: Option<String>,
        /// 服务目录（api 根：src 或 dist）；模式自动判定；缺省自 config 逐级搜 src 优先
        #[arg(short, long)]
        dir: Option<String>,
        /// 源码树根（v0.1.85）：在该目录的子树内**递归**找 `manifest.yaml`；与 `-d` 互斥
        #[arg(long = "module-root", conflicts_with = "dir")]
        module_root: Option<String>,
        /// API 基础路由前缀；缺省用第一条 api 挂载的 prefix（默认 /v1/api）
        #[arg(short, long)]
        base: Option<String>,
        /// 输出文件；缺省 `mcp/mcp-server.js`（相对当前目录）
        #[arg(short, long)]
        out: Option<String>,
        /// tools/list 呈现模式：flat|grouped|routed（覆盖 config，缺省跟随 config）
        #[arg(long = "expose", value_parser = parse_expose)]
        expose: Option<serve::mcp::ExposeMode>,
    },
    /// phpinfo 风格诊断：版本/ABI/插件/后端注册/配置段（值不出）
    Info {
        /// 配置文件路径（缺省自动搜索；未找到用内置默认值）
        #[arg(short, long)]
        config: Option<String>,
    },
}

/// `oj test <sub>`：现有仅 fixture（灌演示数据）。
#[derive(Debug, Subcommand)]
pub enum TestSub {
    /// 灌入模块 fixtures/ 演示数据（dev/test 用；不进 release 产物、不随启动重放）
    Fixture {
        /// 配置文件路径（缺省自动搜索：CWD 逐级向上 config.yaml，兜底 $HOME/.oj/config.yaml）
        #[arg(short, long)]
        config: Option<String>,
        /// 选择挂载（挂载 prefix，如 /v2）：命中 api 挂载 → 用其目录；与 -d 互斥
        #[arg(long = "site")]
        site: Option<String>,
        /// 服务目录；模式自动判定。默认：src 目录存在取 src，否则 dist
        #[arg(short, long)]
        dir: Option<String>,
        /// 源码树根（v0.1.85）：在该目录的子树内**递归**找 `manifest.yaml`，命中即停；
        /// 后端模块名取 `manifest.yaml` 的 `name`（目录名只作定位，不参与身份）。
        /// 与 `-d` 互斥——两者都是「源码树根」，同时给即报错。
        #[arg(long = "module-root", conflicts_with = "dir")]
        module_root: Option<String>,
        /// 目标库（整轮）：config `db:` 段的 profile 名，缺省 default；未声明即 fail-fast
        #[arg(long)]
        db: Option<String>,
        /// 只灌指定模块
        module: Option<String>,
    },
}

/// `oj secret <sub>`。
#[derive(Debug, Subcommand)]
pub enum ConfigCmd {
    /// 建表并从 YAML 导入可写段（默认读 <config-dir>/config.yaml）
    Init {
        /// 目标配置库 DSN
        #[arg(short = 'c', long)]
        dsn: String,
        /// 只校验并打印计划导入段，不建表不写库
        #[arg(long)]
        dry_run: bool,
        /// 源 YAML 路径（默认 <config-dir>/config.yaml）
        #[arg(long)]
        from: Option<std::path::PathBuf>,
        /// 配置基准目录（默认 OJ_CONFIG_DIR 或 CWD）
        #[arg(long)]
        config_dir: Option<std::path::PathBuf>,
    },
    /// 导出 `_oj_config` 中的配置文档（保留 ENC[...]）
    Export {
        /// 目标配置库 DSN
        #[arg(short = 'c', long)]
        dsn: String,
        /// 合并导出未提交的 pending_json（含删除墓碑）
        #[arg(long)]
        include_pending: bool,
        /// 输出文件（缺省打印到 stdout）
        #[arg(short = 'o', long)]
        output: Option<std::path::PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum SecretCmd {
    /// 生成密钥对：密封（X25519，默认）或签名（Ed25519，--alg ed25519；私钥留在本机）
    Keygen {
        /// 输出目录（X25519 落 secrets-private.pem / secrets-public.pem；Ed25519 落 ed25519-*）
        #[arg(long, default_value = ".")]
        out_dir: String,
        /// 覆盖已存在文件（默认拒绝）
        #[arg(long)]
        force: bool,
        /// 密钥算法族：x25519=密封（seal/open 的 ENC[...] 信封，默认）；ed25519=签名
        /// （crypto.verifyEd25519 的作者侧，产 PKCS#8 私钥 + raw 32B 公钥 hex/指纹）
        #[arg(long, value_enum, default_value_t = SecretKeygenAlg::X25519)]
        alg: SecretKeygenAlg,
    },
    /// 把明文封成 `ENC[...]`（密文可直接写进 config.yaml）
    Seal {
        /// 公钥 PEM 路径；缺省取 --config 的 secrets.public_key_path
        #[arg(short, long)]
        key: Option<String>,
        /// 配置文件（只读 secrets.public_key_path）
        #[arg(short, long)]
        config: Option<String>,
        /// 明文；**省略则读 stdin**（命令行参数会进 shell history 与 `ps`）
        value: Option<String>,
    },
    /// 解出 `ENC[...]` 的明文（排障：确认密文与私钥对得上）
    Open {
        /// 私钥 PEM 路径；缺省走 OJ_SECRET_KEY / OJ_SECRET_KEY_FILE / --config
        /// 的 secrets.private_key_path
        #[arg(short, long)]
        key: Option<String>,
        #[arg(short, long)]
        config: Option<String>,
        /// 密文 `ENC[...]`；省略则读 stdin
        value: Option<String>,
    },
}

/// `oj schema <sub>`：现有仅 diff（漂移对账）。
#[derive(Debug, Subcommand)]
pub enum SchemaCmd {
    /// 声明式 schema 与实库只读对账（D001 漂移 / D002 未声明表；有差异退 1）
    Diff {
        /// 配置文件路径（缺省自动搜索：CWD 逐级向上 config.yaml，兜底 $HOME/.oj/config.yaml）
        #[arg(short, long)]
        config: Option<String>,
        /// 服务目录（模式自动判定）；缺省自 config 同级向上逐级搜，src 优先、dist 次之
        #[arg(short, long)]
        dir: Option<String>,
        /// 源码树根（v0.1.85）：在该目录的子树内**递归**找 `manifest.yaml`，命中即停；
        /// 后端模块名取 `manifest.yaml` 的 `name`（目录名只作定位，不参与身份）。
        /// 与 `-d` 互斥——两者都是「源码树根」，同时给即报错。
        #[arg(long = "module-root", conflicts_with = "dir")]
        module_root: Option<String>,
        /// 目标库（整轮）：config `db:` 段的 profile 名，缺省 default；未声明即 fail-fast
        #[arg(long)]
        db: Option<String>,
    },
}

/// 解析 argv；非法参数/帮助/空参由 clap 打印并退出（exit 2）。
pub fn parse_from(
    argv: impl IntoIterator<Item = impl Into<std::ffi::OsString> + Clone>,
) -> Command {
    to_command(Cli::parse_from(argv))
}

/// Cli → 领域参数（server.dir 的 dev 条件默认在此落地）。
fn to_command(cli: Cli) -> Command {
    match cli.command {
        Commands::Serve {
            config,
            config_dir,
            base,
            api_path,
            module_root,
            app_path,
            cert_path,
            key_path,
            console_log,
            daemon,
        } => Command::Serve(ServeArgs {
            config,
            config_dir,
            base,
            api_path,
            module_root,
            app_path,
            cert_path,
            key_path,
            console_log,
            daemon,
        }),
        Commands::Build {
            module,
            config,
            dir,
            module_root,
            out,
            no_minify,
            check,
            bundle,
        } => Command::Build(BuildArgs {
            module,
            config,
            dir,
            module_root,
            out,
            minify: !no_minify,
            check,
            bundle,
        }),
        Commands::Test {
            config,
            base,
            site,
            dir,
            module_root,
            tests,
            format,
            output,
            db,
            redis,
            blob,
            es,
            broker,
            kafka,
            rabbit,
            anonymous,
            command,
        } => match command {
            None => Command::Test(TestCmd::Run(Box::new(TestArgs {
                config,
                base,
                site,
                dir,
                module_root,
                tests,
                format,
                output,
                db,
                redis,
                blob,
                es,
                broker,
                kafka,
                rabbit,
                anonymous,
            }))),
            Some(TestSub::Fixture {
                config,
                site,
                dir,
                module_root,
                db,
                module,
            }) => Command::Test(TestCmd::Fixture(FixtureArgs {
                config,
                site,
                dir,
                module_root,
                module,
                db,
            })),
        },
        Commands::Migrate {
            config,
            site,
            dir,
            module_root,
            db,
            baseline,
            with_seed,
            module,
            format,
        } => Command::Migrate(MigrateArgs {
            config,
            site,
            dir,
            module_root,
            baseline,
            with_seed,
            module,
            db,
            format,
        }),
        Commands::Schema {
            command:
                SchemaCmd::Diff {
                    config,
                    dir,
                    module_root,
                    db,
                },
        } => Command::SchemaDiff(SchemaDiffArgs {
            config,
            dir,
            module_root,
            db,
        }),
        Commands::Config {
            command:
                ConfigCmd::Init {
                    dsn,
                    dry_run,
                    from,
                    config_dir,
                },
        } => Command::ConfigInit(crate::config_cmd::ConfigInitArgs {
            dsn,
            dry_run,
            from,
            config_dir,
        }),
        Commands::Config {
            command:
                ConfigCmd::Export {
                    dsn,
                    include_pending,
                    output,
                },
        } => Command::ConfigExport(crate::config_cmd::ConfigExportArgs {
            dsn,
            include_pending,
            output,
        }),
        Commands::Secret {
            command:
                SecretCmd::Keygen {
                    out_dir,
                    force,
                    alg,
                },
        } => Command::SecretKeygen(SecretKeygenArgs {
            out_dir,
            force,
            alg,
        }),
        Commands::Secret {
            command: SecretCmd::Seal { key, config, value },
        } => Command::SecretSeal(SecretSealArgs { key, config, value }),
        Commands::Secret {
            command: SecretCmd::Open { key, config, value },
        } => Command::SecretOpen(SecretOpenArgs { key, config, value }),
        Commands::Probe {
            command:
                ProbeCmd::Runtime {
                    probes,
                    format,
                    allow_missing,
                },
        } => Command::Probe(ProbeArgs {
            probes,
            format,
            allow_missing,
        }),
        Commands::Exec {
            file,
            code,
            repl,
            config,
            site,
            dir,
            module_root,
            db,
            redis,
            blob,
            es,
            broker,
            kafka,
            rabbit,
            log_file,
            args,
        } => Command::Exec(ExecArgs {
            file,
            code,
            repl,
            config,
            site,
            dir,
            module_root,
            db,
            redis,
            blob,
            es,
            broker,
            kafka,
            rabbit,
            log_file,
            args,
        }),
        Commands::OpenApi {
            config,
            site,
            dir,
            module_root,
            base,
            check,
            out,
        } => Command::OpenApi(OpenApiArgs {
            config,
            site,
            dir,
            module_root,
            base,
            check,
            out,
        }),
        Commands::Mcp {
            config,
            site,
            dir,
            module_root,
            base,
            out,
            expose,
        } => Command::Mcp(McpArgs {
            config,
            site,
            dir,
            module_root,
            base,
            out,
            expose,
        }),
        Commands::Info { config } => Command::Info(InfoArgs { config }),
    }
}

#[cfg(test)]
#[path = "args_tests.rs"]
mod tests;
