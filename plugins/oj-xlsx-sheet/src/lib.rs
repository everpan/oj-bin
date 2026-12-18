//! `oj-xlsx-sheet`：sheet 泛型轴引擎适配层（上游 oj-bin 统一管理；引擎本体在仓内 xlsx-sidecar）。
//!
//! 分工：
//!   - 框架适配（泛型轴装配、OPS 门禁、§3.4 信封、256KiB 上限、inline 字节自暂存、
//!     session 簿记、requestId 注入）在上游 `oj-plugin-ffi` 同仓的
//!     `oj-sheet-framework` crate（plugins/oj-sheet-framework）。
//!   - 本 crate 只做两件事：把 `xlsx_sidecar::protocol::Engine` 实现为框架的
//!     `SheetEngine` trait，并在 `init` 里注册实例、声明 `generic(sheet)` 入口。
//!
//! 因此本 crate 不对上游引入任何引擎源码依赖。

use oj_plugin_ffi::{HostContext, PluginDescriptor, RArc, RResult, RString, oj_plugin_entry};
use xlsx_sidecar::protocol::Engine;

pub use oj_sheet_framework::{
    MAX_INLINE_ARGS, MAX_INLINE_OPEN_ARGS, OPS, dispatch_core_with_id, error_envelope,
};

/// 引擎适配：框架只认「收请求 JSON 行、回 §3.4 响应串」这一个面。
/// 新类型包裹是孤儿规则要求（trait 与 Engine 都来自外部 crate）。
pub struct XlsxEngine(pub Engine);

impl XlsxEngine {
    pub fn new() -> Self {
        Self(Engine::new())
    }
}

impl Default for XlsxEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl oj_sheet_framework::SheetEngine for XlsxEngine {
    fn handle_line(&mut self, line: &str) -> Option<String> {
        self.0.handle_line(line)
    }
}

impl std::ops::Deref for XlsxEngine {
    type Target = Engine;
    fn deref(&self) -> &Engine {
        &self.0
    }
}

impl std::ops::DerefMut for XlsxEngine {
    fn deref_mut(&mut self) -> &mut Engine {
        &mut self.0
    }
}

// 泛型轴：只声明 generic(sheet) 臂，不再装配 typed sheet 槽（两者互斥，同现整包拒载）。
static SHEET_VT: oj_plugin_ffi::GenericVtable = oj_sheet_framework::sheet_vtable();

fn init(_host: RArc<HostContext>, _cfg: RString) -> RResult<PluginDescriptor, RString> {
    oj_sheet_framework::register_engine(XlsxEngine::new());
    // semver 必须是插件自己的版本（框架 v0.1.158 起 descriptor 由下游传入）——
    // 钉成框架 crate 版本会让宿主 `plugins:` 的 semver pin 永远匹配不上。
    RResult::Ok(oj_sheet_framework::descriptor(
        "xlsx-sheet",
        env!("CARGO_PKG_VERSION"),
    ))
}

oj_plugin_entry!(init, generic(sheet) => &SHEET_VT);
