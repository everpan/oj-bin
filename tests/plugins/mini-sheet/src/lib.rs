//! 单轴测试夹具：只提供 sheet 轴（P1.5 提案 vtable，call 一概 Err）——探测
//! 「有轴/无轴」的正例。真实实现见 oj-office（待追认）；本夹具只服务 plugin_loader
//! 探测测试，同时钉 `oj_plugin_entry!(init, sheet => &VT)` 宏形态在真实插件 crate 可用。

use oj_plugin_ffi::{HostContext, RArc, RResult, RString, SheetVtable, oj_plugin_entry};

extern "C" fn call(_op: RString, _args: oj_plugin_ffi::RVec<u8>) -> oj_plugin_ffi::FfiFuture {
    oj_plugin_ffi::ready_err("mini-sheet: not a real sheet backend")
}

static SHEET: SheetVtable = SheetVtable { caps: 1, call };

fn init(
    _host: RArc<HostContext>,
    _cfg: RString,
) -> RResult<oj_plugin_ffi::PluginDescriptor, RString> {
    RResult::Ok(oj_plugin_ffi::PluginDescriptor {
        name: RString::from("mini-sheet"),
        semver: RString::from(env!("CARGO_PKG_VERSION")),
        abi_version: oj_plugin_ffi::ABI_VERSION,
        fingerprint: RString::from(oj_plugin_ffi::HOST_FINGERPRINT),
        desc: RString::from("loader 测试夹具（单轴 sheet）"),
    })
}

oj_plugin_entry!(init, sheet => &SHEET);
