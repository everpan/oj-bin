//! 安全查询构造器：以 sea-query 动态构建 SELECT，标识符全部来自 SchemaRegistry 白名单，
//! 值经参数化绑定。JS 侧经 `db.table(name).select(cols).where({field:op:val}).orderBy([...]).limit(n).all()` 调用。
//!
//! 设计取舍（见评审修订）：
//!   - v1 仅 `AND` 组合，无 `$or`/`$not`（后续可加深度/子句数上限）。
//!   - 过滤操作符收敛为类型化枚举：eq/ne/gt/gte/lt/lte/in/like/isNull。
//!   - orderBy 为 `[{field, dir}]`，不解析 SQL 片段。
//!   - limit 默认 100、硬上限 1000。

mod cond;
mod guards;
mod select;
mod types;
mod verb;

pub(crate) use cond::*;
// 这三个 glob 的使用者是 query_tests 的 `use super::*`（rustc 的 unused 分析
// 不追 glob 链，故显式 allow）；lib 侧仅 query::QueryLimits 被外用。
#[allow(unused_imports)]
pub(crate) use guards::*;
#[allow(unused_imports)]
pub(crate) use select::*;
pub use types::QueryLimits;
#[allow(unused_imports)]
pub(crate) use types::*;
pub(crate) use verb::*;

#[cfg(test)]
#[path = "query_tests.rs"]
mod tests;
