//! sheet 轴 vtable（P1.5 提案，ABI 不变——spec「加轴零破坏」）。
//! 契约形态对齐既有轴家族：宿主与插件共享本结构，vtable 指针擦除为 *const c_void
//! 过线（per-axis 符号 / 自报清单两路同形）。真实实现见 oj-office（待追认）。

use crate::{FfiFuture, RString, RVec};

/// sheet 轴 vtable（P1.5 提案，op 词表待 oj-office 追认——spec docs/superpowers/specs/
/// 2026-12-06-engine-inruntime-design.md §5.8）。caps bit0 = 基础 open/inspect/apply 占位。
/// 二进制安全 RPC 面：载荷 RVec<u8> 进出（拒绝 JSON-string 通道——1.33× base64 反模式），
/// 编码协议由追认任务冻结。
#[stabby::stabby]
#[repr(C)]
pub struct SheetVtable {
    /// 能力协商字（bit0 = 基础 open/inspect/apply 语义占位；后续位随追认任务分配，
    /// 宿主可零调用读协商位——caps 在首槽，见 `sheet_vtable_abi_stable_shape` 钉）。
    pub caps: u64,
    /// 统一 RPC 入口：op 词表与 RVec<u8> 载荷编码由追认任务冻结（插件侧实现须经
    /// `catch_future` 收敛 panic——宿主对 vtable 方法无 catch_unwind）。
    pub call: extern "C" fn(op: RString, args: RVec<u8>) -> FfiFuture,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ABI 稳定形态钉（P1.5 提案冻结面）：首槽 caps（偏移 0，宿主可零调用读协商位）、
    /// stabby 可转译（IStable bound 编译期生效，字段类型漂移即本测试编译失败）、
    /// Cargo.lock stabby 版本串无漂移（stabby 72 布局与编译器强耦合，锁升级须
    /// 人工重审本结构与全部既有 vtable）。
    #[test]
    fn sheet_vtable_abi_stable_shape() {
        extern "C" fn call(_op: RString, _args: RVec<u8>) -> FfiFuture {
            unreachable!("布局钉只取地址，不调用")
        }
        let vt = SheetVtable { caps: 1, call };
        let base = &vt as *const _ as usize;
        assert_eq!(
            &vt.caps as *const _ as usize - base,
            0,
            "caps 必须是首槽（偏移 0）"
        );
        fn assert_istable<T: stabby::IStable>() {}
        assert_istable::<SheetVtable>();
        assert_istable::<FfiFuture>();
        let lock =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../Cargo.lock")).unwrap();
        // Windows CI 检出 Cargo.lock 为 CRLF（autocrlf），裸 contains 匹配不上 LF 串——
        // 先剥 \r（与 build.rs lock_version 的 lines()+trim() 同一容错口径）。
        assert!(
            lock.replace('\r', "")
                .contains("name = \"stabby\"\nversion = \"72.1.16\""),
            "Cargo.lock stabby 版本漂移——SheetVtable 布局需人工重审后再放行"
        );
    }
}
