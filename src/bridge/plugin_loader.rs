//! PluginLoader：四级路径解析 + 清单/扫描双模式装配 + 七类失败分类（spec §4/§5）。
//! 约定：ABI_VERSION 严格相等是唯一硬门禁；构建指纹不符仅告警（eprintln）。

use super::ffi;
use crate::bridge::dialect_caps::{CapsError, DialectInfo, caps_from_json};
use oj_plugin_ffi::{
    ABI_VERSION, AXIS_KIND_GENERIC, HOST_FINGERPRINT, HostContext, PluginDescriptor, RArc, RString,
};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once};

/// 七类加载失败（spec §4），各自独立错误文案。
#[derive(Debug)]
pub enum PluginLoadError {
    FileMissing {
        path: PathBuf,
    },
    /// 含 glibc 基线不满足。
    PlatformMismatch {
        path: PathBuf,
        detail: String,
    },
    /// 透出 loader 原始错误。
    DependencyResolution {
        path: PathBuf,
        loader_text: String,
    },
    AbiMismatch {
        plugin: u32,
        host: u32,
        /// 插件构建指纹（descriptor 内报告；abi 符号门禁早于 descriptor 时记为 "<unknown>"）。
        plugin_fp: String,
        /// 宿主构建指纹（HOST_FINGERPRINT）。
        host_fp: String,
    },
    /// 清单锁 `plugins.lock.json` 存在时，目录中多出未登记的 `.so`（增量覆盖/残留旧插件的典型症状）。
    ExtraPluginFile {
        path: PathBuf,
    },
    SymbolMissing {
        path: PathBuf,
        symbol: &'static str,
    },
    /// db 轴 `describe()` 能力集解析失败（互斥组缺/多、未知串、缺 dialect）。fail-loud 且点名违规串。
    BadCaps {
        source: CapsError,
    },
    IdentityMismatch {
        expected: String,
        actual: String,
    },
    /// init 返回错误或 panic。
    InitFailed {
        name: String,
        detail: String,
    },
}

impl fmt::Display for PluginLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FileMissing { path } => write!(f, "plugin file missing: {}", path.display()),
            Self::PlatformMismatch { path, detail } => {
                write!(f, "plugin platform mismatch: {} ({detail})", path.display())
            }
            Self::DependencyResolution { path, loader_text } => {
                write!(
                    f,
                    "plugin dependency resolution failed: {} ({loader_text})",
                    path.display()
                )
            }
            Self::AbiMismatch {
                plugin,
                host,
                plugin_fp,
                host_fp,
            } => {
                write!(
                    f,
                    "plugin ABI mismatch: plugin={plugin} host={host} (rebuild plugin against oj-plugin-ffi ABI {host}); \
                     plugin fingerprint [{plugin_fp}] host fingerprint [{host_fp}]; \
                     请重新整体拷贝 bin/，禁止增量覆盖（partial copy 会让新能力表现为 unsupported）"
                )
            }
            Self::ExtraPluginFile { path } => {
                write!(
                    f,
                    "plugin file not in plugins.lock.json: {} (lock 要求整体拷贝 bin/，禁止增量覆盖；\
                     删除该文件或重新 `cargo xtask build`——注意 `cargo xtask plugin <name>` 只拷单个库、\
                     不刷新锁)",
                    path.display()
                )
            }
            Self::SymbolMissing { path, symbol } => {
                write!(
                    f,
                    "plugin symbol missing: {} (symbol `{symbol}`)",
                    path.display()
                )
            }
            Self::BadCaps { source } => {
                write!(f, "plugin db capability error: {source}")
            }
            Self::IdentityMismatch { expected, actual } => {
                write!(
                    f,
                    "plugin identity mismatch: expected '{expected}', got '{actual}'"
                )
            }
            Self::InitFailed { name, detail } => {
                write!(f, "plugin init failed: {name} ({detail})")
            }
        }
    }
}

impl std::error::Error for PluginLoadError {}

/// 清单条目：插件名 + 可选 "@semver" pin（spec §决策表）。
#[derive(Debug, Clone)]
pub struct PluginManifestEntry {
    pub name: String,
    pub semver_pin: Option<String>,
}

/// init 后宿主取得的各轴工厂槽位（未实现轴为 None）。
#[derive(Default)]
pub struct Registrations {
    pub es: Option<&'static oj_plugin_ffi::EsBackendVtable>, // Task 3.3 起填
    pub db: Option<&'static oj_plugin_ffi::DataAccessorVtable>, // Task 4.1 起填
    pub blob: Option<&'static oj_plugin_ffi::BlobBackendVtable>, // Task 4.2 起填
    pub bus: Option<&'static oj_plugin_ffi::EventBrokerVtable>, // Task 4.3 起填
    pub kv: Option<&'static oj_plugin_ffi::KVStoreVtable>,   // Task 4.4 起填
    pub auth: Option<&'static oj_plugin_ffi::AuthGuardVtable>, // Task auth-1 起
    pub mq: Option<&'static oj_plugin_ffi::MqVtable>,        // mq 命名客户端（spec 2026-09-07）
    pub mail: Option<&'static oj_plugin_ffi::MailVtable>,    // mail 投递（spec 2026-09-15）
    pub ldap: Option<&'static oj_plugin_ffi::LdapVtable>,    // ldap 目录/鉴权（oj-ldap 轴）
    // sheet 表格轴（P1.5 提案 v0.1.152，spec §5.8）。ABI 面照常探测填写；JS 分发自
    // v0.1.156 起走泛型轴通道（docs/19 S1：`generic(sheet)` → op_axis_call），typed
    // 槽仅作能力探测/对拍面（与 generic 声明互斥，见装配层）。
    pub sheet: Option<&'static oj_plugin_ffi::SheetVtable>,
}

pub struct LoadedPlugin {
    pub descriptor: PluginDescriptor,
    pub registrations: Registrations,
    /// 泛型轴：kind = GENERIC 的声明落此 vec（vtable 按 GenericVtable 解释）——
    /// 轴名重复或与 typed sheet 槽同现由装配层 fail-fast。
    pub generic_axes: Vec<(String, &'static oj_plugin_ffi::GenericVtable)>,
    /// init 前探测的声明配置段键（oj_plugin_config_key；旧插件 None）。
    pub config_key: Option<String>,
    /// db 轴声明的能力集（T5 `caps_from_json` 解析结果；非 db 轴插件为 None）。
    /// 启动横幅 / `plugins()` op 的 caps 列同源。
    pub caps: Option<DialectInfo>,
}

impl fmt::Debug for LoadedPlugin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoadedPlugin")
            .field("name", &&self.descriptor.name[..])
            .field("semver", &&self.descriptor.semver[..])
            .field("abi_version", &self.descriptor.abi_version)
            .finish()
    }
}

/// 插件自省信息（op_plugins 输出 + `GET {base}/plugins`；JS `plugins()` →
/// [{name, semver, abi_version, fingerprint, description, host_abi_version}]，
/// spec §4 升级核对 + §2 注册表自省并入）。
#[derive(Clone, serde::Serialize)]
pub struct PluginInfo {
    pub name: String,
    pub semver: String,
    pub abi_version: u32,
    pub fingerprint: String,
    /// 插件自描述（descriptor.desc，插件作者填写；运维/监控据此辨识插件用途）。
    pub description: String,
    /// 宿主当前 ABI_VERSION（插件不必与此一致，运维据此核对升级窗口）。
    pub host_abi_version: u32,
    /// db 轴声明的能力位（T13：启动横幅与 `plugins()` op 同源；非 db 轴插件为 None）。
    pub caps: Option<DialectInfo>,
}

impl PluginInfo {
    /// 完整性回归钉（v0.1.58 移除恒空的 unknown_axes 时补）：序列化面键集固定，
    /// `GET {base}/plugins` / ojInfo() / JS `plugins()` 的消费者以此为准。
    pub fn serialized_keys() -> &'static [&'static str] {
        &[
            "name",
            "semver",
            "abi_version",
            "fingerprint",
            "description",
            "host_abi_version",
            "caps",
        ]
    }
}

impl From<&LoadedPlugin> for PluginInfo {
    fn from(p: &LoadedPlugin) -> Self {
        Self {
            name: p.descriptor.name[..].to_string(),
            semver: p.descriptor.semver[..].to_string(),
            abi_version: p.descriptor.abi_version,
            fingerprint: p.descriptor.fingerprint[..].to_string(),
            description: p.descriptor.desc[..].to_string(),
            host_abi_version: ABI_VERSION,
            // 序列化口径 = describe 词汇（DialectInfo 的 Serialize 走 to_wire）。
            caps: p.caps.clone(),
        }
    }
}

/// 从 auth vtable 构造 core 守卫（oj 装配直接消费注册槽时使用）。
pub fn auth_guard_from_vtable(
    vt: &'static oj_plugin_ffi::AuthGuardVtable,
) -> Arc<dyn crate::bridge::AuthGuard> {
    Arc::new(super::ffi::FfiAuthGuard::new(vt))
}

/// 从已加载插件的 auth 注册槽构造 core 守卫（Task auth-1：实现迁入 oj-auth cdylib 插件）。
pub fn auth_guard(loaded: &LoadedPlugin) -> Option<Arc<dyn crate::bridge::AuthGuard>> {
    loaded.registrations.auth.map(auth_guard_from_vtable)
}

/// 从已加载插件的 es 注册槽构造 core 适配器（handle 0 = 单 es endpoint 约定）。
/// spec §3 适配器层：插件产 vtable，core 侧 `FfiEsBackend` 包装成 core trait 供 op 消费；
/// 构造放 core（ffi 模块 pub(crate)，unsafe 不外泄），装配层只经此安全入口。
pub fn es_backend(loaded: &LoadedPlugin) -> Option<Arc<dyn crate::bridge::EsBackend>> {
    loaded.registrations.es.map(|vt| {
        Arc::new(super::ffi::FfiEsBackend::new(0, vt)) as Arc<dyn crate::bridge::EsBackend>
    })
}

/// 从已加载插件的 db 注册槽构造 core 工厂（scheme 由插件 vtable 自报，Task 4.1）。
/// 装配期解析 `describe()` 为闭集 `DialectInfo`：失败（互斥组缺/多、未知串、缺 dialect）
/// 即 `BadCaps` 拒载，错误点名违规串（T5：fail-loud，杜绝 typo 插件把裸 `?` 发给 Oracle）。
pub fn db_backend(
    loaded: &LoadedPlugin,
) -> Result<Option<Arc<dyn crate::bridge::DbBackend>>, PluginLoadError> {
    let vt = match loaded.registrations.db {
        Some(vt) => vt,
        None => return Ok(None),
    };
    let info: DialectInfo =
        caps_from_json(&(vt.describe)()[..]).map_err(|e| PluginLoadError::BadCaps { source: e })?;
    Ok(Some(Arc::new(super::ffi::FfiDbBackend::new(
        &loaded.descriptor.name[..],
        vt,
        info.clone(),
    )) as Arc<dyn crate::bridge::DbBackend>))
}

/// 从已加载插件的 bus 注册槽构造 core 工厂（kind 由插件名去 "bus-" 前缀推断，
/// Task 4.3；connect 时经 vtable 产 FfiEventBroker）。
pub fn bus_backend(loaded: &LoadedPlugin) -> Option<Arc<dyn crate::bridge::BusBackend>> {
    loaded.registrations.bus.map(|vt| {
        Arc::new(super::ffi::FfiBusBackend::new(
            &loaded.descriptor.name[..],
            vt,
        )) as Arc<dyn crate::bridge::BusBackend>
    })
}

/// 从已加载插件的 kv 注册槽构造 core 适配器（Task 4.4；redis.default 单实例，
/// 装配期经 vtable connect，未声明仍 InMemoryKV 内置兜底）。
pub async fn kv_backend_connect(
    vt: &'static oj_plugin_ffi::KVStoreVtable,
    url: &str,
) -> Result<Arc<dyn crate::bridge::KVStore>, String> {
    let cfg_json = serde_json::json!({ "url": url }).to_string();
    let fut = (vt.connect)(RString::from(cfg_json.as_str()));
    let bytes = super::ffi::await_ffi(fut)
        .await
        .map_err(|e| format!("kv connect: {e}"))?;
    let handle = serde_json::from_slice::<serde_json::Value>(&bytes)
        .map_err(|e| format!("kv connect decode: {e}"))?
        .get("handle")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| "kv connect: missing handle".to_string())?;
    Ok(Arc::new(super::ffi::FfiKVStore::new(handle, vt)) as Arc<dyn crate::bridge::KVStore>)
}

/// 经 blob vtable `connect` 建立后端（Task 4.2；装配期调用，handle 由插件分配）。
/// cfg_json 为后端 JSON 配置（每后端一份，按值传入，spec §3 有意的边界）。
pub async fn blob_backend_connect(
    vt: &'static oj_plugin_ffi::BlobBackendVtable,
    name: &str,
    cfg_json: &str,
) -> Result<Arc<dyn crate::bridge::BlobBackend>, String> {
    let fut = (vt.connect)(RString::from(name), RString::from(cfg_json));
    let bytes = super::ffi::await_ffi(fut)
        .await
        .map_err(|e| format!("blob connect: {e}"))?;
    let handle = serde_json::from_slice::<serde_json::Value>(&bytes)
        .map_err(|e| format!("blob connect decode: {e}"))?
        .get("handle")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| "blob connect: missing handle".to_string())?;
    Ok(Arc::new(super::ffi::FfiBlobBackend::new(handle, vt))
        as Arc<dyn crate::bridge::BlobBackend>)
}

/// 加载路径解析（spec §4）：OJ_PLUGINS_DIR > oj.toml plugins_dir >
/// 打包布局（OJ_BUNDLED_LD 上溯两级得 <bin>/plugins，仅打包形态）>
/// <exe>/plugins > <workspace_root>/bin/plugins（与 xtask 产物归置同形）。
/// relative 一律相对 oj.toml 所在目录（config_dir）。返回最终目录 = <plugins_dir>/<host-triple>/。
/// 显式配置 1/2 而目录不存在 → Err；默认候选不存在 → Ok(None)（零插件）。
pub fn resolve_plugins_dir(
    config_dir: &Path,
    toml_plugins_dir: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    let abs = |p: &Path| {
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            config_dir.join(p)
        }
    };
    let explicit = match std::env::var_os("OJ_PLUGINS_DIR") {
        Some(v) => Some(abs(Path::new(&v))),
        None => toml_plugins_dir.map(abs),
    };
    if let Some(base) = explicit {
        let dir = base.join(ffi::triple());
        return if dir.is_dir() {
            Ok(Some(dir))
        } else {
            Err(format!("plugins dir not found: {}", dir.display()))
        };
    }
    let mut candidates = Vec::new();
    // 打包形态（deploy.sh / npm 启动器注入 OJ_BUNDLED_LD，ld 位于 <bin>/lib/）：
    // 进程经「exec 动态加载器」启动，current_exe() 指向 ld-linux 而非真实二进制，
    // exe 侧候选必落空（拼出 <bin>/lib/plugins）——由 ld 路径上溯两级得 <bin>，
    // 其 plugins/ 才是真实插件目录。置于 exe 候选之前：打包布局是确定事实，
    // 启发式只是兜底。OJ_BUNDLED_LD 未设置（非打包形态）则无此候选，行为不变。
    if let Some(ld) = std::env::var_os("OJ_BUNDLED_LD") {
        let ld = PathBuf::from(ld);
        if let Some(bin_dir) = ld.parent().and_then(|p| p.parent()) {
            candidates.push(bin_dir.join("plugins"));
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("plugins"));
    }
    candidates.push(ffi::workspace_root().join("bin").join("plugins"));
    for base in candidates {
        let dir = base.join(ffi::triple());
        if dir.is_dir() {
            return Ok(Some(dir));
        }
    }
    Ok(None)
}

/// 宿主 panic hook：装配首个插件前安装一次，输出当前插件上下文与构建指纹用于归因（spec §3）。
fn install_panic_hook() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let ctx = CURRENT_PLUGIN.lock().unwrap();
            if let Some(name) = ctx.as_ref() {
                eprintln!(
                    "[oj-plugin] panic while loading plugin '{name}' (host fingerprint: {HOST_FINGERPRINT})"
                );
            }
            prev(info);
        }));
    });
}

/// 当前正在 init 的插件名（panic 归因上下文）。
static CURRENT_PLUGIN: Mutex<Option<String>> = Mutex::new(None);

/// M-2：RAII 守卫——持有期间 CURRENT_PLUGIN 指向当前插件，Drop 时复位。
/// 即使 init 期宿主 panic（如 cfg_for 失败），也能自动恢复，避免残留旧名导致后续归因错。
struct CurrentPluginGuard;
impl Drop for CurrentPluginGuard {
    fn drop(&mut self) {
        *CURRENT_PLUGIN.lock().unwrap() = None;
    }
}

/// 宿主回调集（进程级单例）。
pub fn host_context() -> RArc<HostContext> {
    static CTX: Mutex<Option<RArc<HostContext>>> = Mutex::new(None);
    let mut g = CTX.lock().unwrap();
    g.get_or_insert_with(|| {
        RArc::new(HostContext {
            log: host_log,
            deliver: super::ffi::host_deliver,
        })
    })
    .clone()
}

extern "C" fn host_log(level: u8, msg: RString) {
    let m = &msg[..];
    match level {
        0 => tracing::trace!(target: "oj-plugin", "{m}"),
        1 => tracing::debug!(target: "oj-plugin", "{m}"),
        3 => tracing::warn!(target: "oj-plugin", "{m}"),
        4 => tracing::error!(target: "oj-plugin", "{m}"),
        _ => tracing::info!(target: "oj-plugin", "{m}"),
    }
}

/// 加载单个库文件并完成全部门禁。expected: 清单模式 Some(entry)，扫描模式 None。
fn load_one(
    path: &Path,
    expected: Option<&PluginManifestEntry>,
    host: RArc<HostContext>,
    cfg_for: &dyn Fn(&str, Option<&str>) -> String,
) -> Result<LoadedPlugin, PluginLoadError> {
    install_panic_hook();
    let lib = unsafe { ffi::load_forget(path)? };

    let abi_sym =
        unsafe { lib.get::<extern "C" fn() -> u32>(b"oj_plugin_abi_version") }.map_err(|_| {
            PluginLoadError::SymbolMissing {
                path: path.to_path_buf(),
                symbol: "oj_plugin_abi_version",
            }
        })?;
    let plugin_abi = abi_sym();
    if plugin_abi != ABI_VERSION {
        return Err(PluginLoadError::AbiMismatch {
            plugin: plugin_abi,
            host: ABI_VERSION,
            plugin_fp: "<unknown before init>".to_string(),
            host_fp: HOST_FINGERPRINT.to_string(),
        });
    }

    let init_sym = unsafe {
        lib.get::<extern "C" fn(
            RArc<HostContext>,
            RString,
        ) -> oj_plugin_ffi::RResult<PluginDescriptor, RString>>(b"oj_plugin_init")
    }
    .map_err(|_| PluginLoadError::SymbolMissing {
        path: path.to_path_buf(),
        symbol: "oj_plugin_init",
    })?;

    // cfg 键 = 清单名或文件 stem（去 lib 前缀）。
    let probe = expected
        .map(|e| e.name.clone())
        .unwrap_or_else(|| file_stem_name(path));
    // 声明配置段键须在 init 前探测（init 就要吃 cfg，不能依赖 init 返回的 descriptor）。
    let config_key = unsafe {
        lib.get::<extern "C" fn() -> RString>(b"oj_plugin_config_key")
            .ok()
            .map(|f| f()[..].to_string())
    };
    // M-2：RAII 守卫管理 CURRENT_PLUGIN。即便下面 cfg_for / init_sym panic，
    // 守卫 Drop 也会复位，避免残留旧名。
    *CURRENT_PLUGIN.lock().unwrap() = Some(probe.clone());
    let _guard = CurrentPluginGuard;
    let r = init_sym(
        host,
        RString::from(cfg_for(&probe, config_key.as_deref()).as_str()),
    );

    let descriptor = match std::result::Result::from(r) {
        Ok(d) => d,
        Err(e) => {
            return Err(PluginLoadError::InitFailed {
                name: probe,
                detail: e[..].to_string(),
            });
        }
    };

    // 硬门禁第二道：descriptor 内报告的 abi 也必须等值（防御插件绕过宏手写符号）。
    if descriptor.abi_version != ABI_VERSION {
        return Err(PluginLoadError::AbiMismatch {
            plugin: descriptor.abi_version,
            host: ABI_VERSION,
            plugin_fp: descriptor.fingerprint[..].to_string(),
            host_fp: HOST_FINGERPRINT.to_string(),
        });
    }

    // 指纹比对：不符仅告警不 fail（spec §3）。
    if &descriptor.fingerprint[..] != HOST_FINGERPRINT {
        eprintln!(
            "[oj-plugin] fingerprint mismatch: plugin '{}' built with [{}], host [{}]",
            &descriptor.name[..],
            &descriptor.fingerprint[..],
            HOST_FINGERPRINT
        );
    }

    if let Some(entry) = expected {
        let name = &descriptor.name[..];
        let semver = &descriptor.semver[..];
        if name != entry.name.as_str() {
            return Err(PluginLoadError::IdentityMismatch {
                expected: entry.name.clone(),
                actual: name.to_string(),
            });
        }
        if let Some(pin) = &entry.semver_pin
            && semver != pin.as_str()
        {
            return Err(PluginLoadError::IdentityMismatch {
                expected: format!("{}@{pin}", entry.name),
                actual: format!("{}@{semver}", entry.name),
            });
        }
    }

    // init 后探测轴（自报清单优先，旧符号回退）：句柄已泄漏进程期存活，
    // vtable 指针永久有效，探测后不持有 lib 引用。
    let (registrations, generic_axes) = unsafe { probe_axes(lib, &probe) };

    // db 轴声明的能力集（T5 门禁同款解析）：仅 db 轴插件有；解析失败在此**告警点名**，
    // 真正的拒载仍由装配层 `db_backend` 负责（那里有 cfg 上下文与统一错误出口）。
    // 不静默 `.ok()`：否则 typo 能力串的插件在 `/plugins` 只表现为 `caps: null`，无从排障。
    let caps = match registrations.db {
        Some(vt) => match caps_from_json(&(vt.describe)()[..]) {
            Ok(c) => Some(c),
            Err(e) => {
                eprintln!(
                    "[oj-plugin] '{}': describe() rejected: {e} (assembly will refuse this db plugin)",
                    &descriptor.name[..]
                );
                None
            }
        },
        None => None,
    };

    Ok(LoadedPlugin {
        descriptor,
        registrations,
        generic_axes,
        config_key,
        caps,
    })
}

/// 清单锁：build 末尾由 xtask 产出 `plugins.lock.json`，列出随包发布的插件
/// `[{name, abi, fingerprint}]`。目录中存在但未登记的 `.so` 视为增量覆盖残留 → 拒载。
#[derive(serde::Deserialize)]
struct PluginLockEntry {
    name: String,
    #[allow(dead_code)]
    abi: u32,
    #[allow(dead_code)]
    fingerprint: String,
}

/// 读取目录内的 `plugins.lock.json`（不存在 → None，不强制锁）。
fn read_plugins_lock(dir: &Path) -> Option<Vec<PluginLockEntry>> {
    let p = dir.join("plugins.lock.json");
    let Ok(s) = std::fs::read_to_string(&p) else {
        return None;
    };
    serde_json::from_str(&s).ok()
}

/// 锁 ↔ 实物**反向**对账（should-fix）：只查「目录里多了什么」是半把锁——「锁里登记了但
/// 目录里没有」（少拷）与「加载出的 abi/fingerprint 与锁不符」（混入别的构建产物）同样说明
/// 这次部署不是一次整体拷贝。
///
/// 两者都只 **stderr 告警**、不拒载：安全边界由 ABI 严格相等门禁 + 未登记文件拒载承担；
/// 这两种情形不产生「旧能力被当成新能力」的错误语义，只是部署不完整的早期信号。
/// 返回文案（而非直接打印）便于单测断言。
fn lock_divergences(loaded: &[LoadedPlugin], lock: &[PluginLockEntry]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for p in loaded {
        let name = &p.descriptor.name[..];
        seen.insert(name);
        let Some(e) = lock.iter().find(|e| e.name == name) else {
            continue; // 未登记：扫描模式已由 reject_unlocked_files 拒载，此处不重复报。
        };
        if e.abi != p.descriptor.abi_version || e.fingerprint != p.descriptor.fingerprint[..] {
            out.push(format!(
                "[oj-plugin] '{name}': loaded abi/fingerprint differ from plugins.lock.json \
                 (lock abi={} fingerprint={}; loaded abi={} fingerprint={}) — bin/ 不是同一次构建的整体拷贝",
                e.abi,
                e.fingerprint,
                p.descriptor.abi_version,
                p.descriptor.fingerprint
            ));
        }
    }
    let mut missing: Vec<&str> = lock
        .iter()
        .map(|e| e.name.as_str())
        .filter(|n| !seen.contains(n))
        .collect();
    if !missing.is_empty() {
        missing.sort();
        out.push(format!(
            "[oj-plugin] plugins.lock.json lists {} plugin(s) missing from this directory: {} — \
             整体拷贝不完整（缺插件的能力会表现为 unsupported）",
            missing.len(),
            missing.join(", ")
        ));
    }
    out
}

/// 锁内登记面校验：目录里出现锁未登记的库文件 → 报错点名（按文件名字典序取第一个，
/// 保证确定性可复现）。抽成独立函数是为了能在不 dlopen 的前提下单测。
fn reject_unlocked_files(
    files: &[PathBuf],
    lock: &[PluginLockEntry],
) -> Result<(), PluginLoadError> {
    let locked: std::collections::HashSet<&str> = lock.iter().map(|e| e.name.as_str()).collect();
    let mut extra: Vec<&PathBuf> = files
        .iter()
        .filter(|p| !locked.contains(file_stem_name(p).as_str()))
        .collect();
    extra.sort();
    match extra.first() {
        Some(p) => Err(PluginLoadError::ExtraPluginFile { path: (*p).clone() }),
        None => Ok(()),
    }
}

/// 宿主认识的类型化轴（10 个；sheet 的泛型声明自 v0.1.156 起允许——与 typed 槽
/// 互斥，装配层裁决）。清单按名匹配的右值表 + 回退逐轴 dlsym 共用。
/// pub(crate)：crate 内部实现细节（评审 M2/M4——非公共契约，xtask 不再 import）。
pub(crate) const TYPED_AXES: &[&str] = &[
    "es", "db", "blob", "bus", "kv", "auth", "mq", "mail", "ldap", "sheet",
];

/// init 成功后轴探测：`oj_plugin_axes()` 自报清单优先；缺符号回落逐轴 dlsym
/// `oj_plugin_axis_<name>() -> *const c_void`（缺符号或返回 null = 不提供该轴，非错误）。
unsafe fn probe_axes(
    lib: &libloading::Library,
    plugin_name: &str,
) -> (
    Registrations,
    Vec<(String, &'static oj_plugin_ffi::GenericVtable)>,
) {
    if let Ok(f) = unsafe {
        lib.get::<unsafe extern "C" fn() -> oj_plugin_ffi::RVec<oj_plugin_ffi::AxisDecl>>(
            b"oj_plugin_axes",
        )
    } {
        let decls = unsafe { f() };
        return classify_axes(plugin_name, decls.iter());
    }
    eprintln!(
        "[oj-plugin] '{plugin_name}': no oj_plugin_axes symbol, falling back to per-axis dlsym (deprecated; rebuild plugin)"
    );
    // 回退：逐轴 dlsym（填 Registrations；旧插件无自报清单，泛型轴不适用）。
    let mut r = Registrations::default();
    for axis in TYPED_AXES {
        let sym = format!("oj_plugin_axis_{axis}");
        let Ok(f) = (unsafe {
            lib.get::<unsafe extern "C" fn() -> *const std::ffi::c_void>(sym.as_bytes())
        }) else {
            continue;
        };
        let vt = unsafe { f() };
        if vt.is_null() {
            continue;
        }
        fill_typed_slot(&mut r, axis, vt);
    }
    (r, Vec::new())
}

/// 自报清单分类：按 kind 路由——TYPED 且名在 TYPED_AXES 填 typed 槽；
/// TYPED 且名不在 → eprintln 告警后忽略（v0.1.58 起不再搬运进 unknown_axes 字段：
/// 泛型轴通道已承接一切合法新轴，typed 未知名是插件/宿主版本错配，告警即终点）；
/// GENERIC → 泛型轴（同名冲突检查不变，仍在装配层）。
fn classify_axes<'a>(
    plugin_name: &str,
    decls: impl Iterator<Item = &'a oj_plugin_ffi::AxisDecl>,
) -> (
    Registrations,
    Vec<(String, &'static oj_plugin_ffi::GenericVtable)>,
) {
    let mut r = Registrations::default();
    let mut generic = Vec::new();
    for d in decls {
        let name = d.name[..].to_string();
        // v0.1.84：空 vtable 与回退路径同款跳过（dlsym 侧有 is_null 检查，清单侧此前没有
        // ——裸 cast 出空 & 直接进了 Registrations/generic_axes，首次调用即 SIGSEGV）。
        if d.vtable.is_null() {
            eprintln!(
                "[oj-plugin] '{plugin_name}': axis '{name}' declared with null vtable, ignoring"
            );
            continue;
        }
        if d.kind == AXIS_KIND_GENERIC {
            // 安全前提：插件按 GenericVtable 形状构造该 vtable（信任边界同既有轴）。
            generic.push((name, unsafe {
                &*(d.vtable as *const oj_plugin_ffi::GenericVtable)
            }));
        } else if TYPED_AXES.contains(&name.as_str()) {
            fill_typed_slot(&mut r, &name, d.vtable);
        } else {
            eprintln!(
                "[oj-plugin] '{plugin_name}': typed axis '{name}' not in host TYPED_AXES, ignoring"
            );
        }
    }
    (r, generic)
}

/// 把一个自报/回退的 vtable 指针填入对应 typed 槽（cast 在臂内，与既有形态一致）。
fn fill_typed_slot(r: &mut Registrations, axis: &str, vt: *const std::ffi::c_void) {
    match axis {
        "es" => r.es = Some(unsafe { &*(vt as *const oj_plugin_ffi::EsBackendVtable) }),
        "db" => r.db = Some(unsafe { &*(vt as *const oj_plugin_ffi::DataAccessorVtable) }),
        "blob" => r.blob = Some(unsafe { &*(vt as *const oj_plugin_ffi::BlobBackendVtable) }),
        "bus" => r.bus = Some(unsafe { &*(vt as *const oj_plugin_ffi::EventBrokerVtable) }),
        "kv" => r.kv = Some(unsafe { &*(vt as *const oj_plugin_ffi::KVStoreVtable) }),
        "auth" => r.auth = Some(unsafe { &*(vt as *const oj_plugin_ffi::AuthGuardVtable) }),
        "mq" => r.mq = Some(unsafe { &*(vt as *const oj_plugin_ffi::MqVtable) }),
        "mail" => r.mail = Some(unsafe { &*(vt as *const oj_plugin_ffi::MailVtable) }),
        "ldap" => r.ldap = Some(unsafe { &*(vt as *const oj_plugin_ffi::LdapVtable) }),
        "sheet" => r.sheet = Some(unsafe { &*(vt as *const oj_plugin_ffi::SheetVtable) }),
        _ => unreachable!("TYPED_AXES 与 fill_typed_slot 分支不同步"),
    }
}

impl Registrations {
    /// 该轴是否被提供（`None` = 轴名不在 `TYPED_AXES`）。
    /// 与 `probe_axes` **同文件相邻**，加轴时两处映射可对照着改，不再有跨 crate 漂移的
    /// 余地（规格评审 I-2：`tools/xtask` 曾各自维护一份同名映射，加轴漏改即回归）。
    /// 刻意返回 `Option` 而非 `unreachable!`：漏改的后果应是可读报错，不是 panic。
    pub fn provides(&self, axis: &str) -> Option<bool> {
        Some(match axis {
            "es" => self.es.is_some(),
            "db" => self.db.is_some(),
            "blob" => self.blob.is_some(),
            "bus" => self.bus.is_some(),
            "kv" => self.kv.is_some(),
            "auth" => self.auth.is_some(),
            "mq" => self.mq.is_some(),
            "mail" => self.mail.is_some(),
            "ldap" => self.ldap.is_some(),
            "sheet" => self.sheet.is_some(),
            _ => return None,
        })
    }
}

fn file_stem_name(path: &Path) -> String {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    stem.strip_prefix("lib").unwrap_or(stem).to_string()
}

/// 按清单装配：文件缺失/任何校验失败 → fail fast（Err）。
pub fn load_manifest(
    dir: &Path,
    manifest: &[PluginManifestEntry],
    host: RArc<HostContext>,
    cfg_for: &dyn Fn(&str, Option<&str>) -> String,
) -> Result<Vec<LoadedPlugin>, PluginLoadError> {
    let mut out = Vec::with_capacity(manifest.len());
    for entry in manifest {
        let path = dir.join(ffi::plugin_file_name(&entry.name));
        out.push(load_one(&path, Some(entry), host.clone(), cfg_for)?);
    }
    Ok(out)
}

/// 扫描装配（缺省模式）：加载 dir 下全部符合命名约定的库文件（文件名排序保确定性）；
/// 目录不存在/为空 → Ok(vec![])；扫描到但校验失败 → Err（不静默跳过，spec §5）。
/// cfg_for 与清单模式共用：cfg 键 = 文件 stem（去 lib 前缀），auth/es 等按名注入
/// 真实 cfg，其余插件得 "{}"（否则扫描到的 cfg 型插件只能拿空 cfg 静默降级）。
pub fn load_scanned(
    dir: &Path,
    host: RArc<HostContext>,
    cfg_for: &dyn Fn(&str, Option<&str>) -> String,
) -> Result<Vec<LoadedPlugin>, PluginLoadError> {
    if !dir.is_dir() {
        return Ok(vec![]);
    }
    let lock = read_plugins_lock(dir);
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| PluginLoadError::DependencyResolution {
            path: dir.to_path_buf(),
            loader_text: format!("read_dir: {e}"),
        })?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| ffi::is_plugin_file(p))
        .collect();
    // 清单锁存在 → 未在锁内登记的 `.so` 直接拒载（点名文件），杜绝增量覆盖残留旧插件
    // 偷偷被加载、却因 ABI/能力不对等而上演「新能力表现为 unsupported」。
    if let Some(lock) = &lock {
        reject_unlocked_files(&files, lock)?;
    }
    files.sort();
    let mut out = Vec::with_capacity(files.len());
    for path in files {
        out.push(load_one(&path, None, host.clone(), cfg_for)?);
    }
    if let Some(lock) = &lock {
        for w in lock_divergences(&out, lock) {
            eprintln!("{w}");
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "plugin_loader_cov_tests.rs"]
mod cov_tests;

#[cfg(test)]
#[path = "plugin_loader_cov2_tests.rs"]
mod cov2_tests;
