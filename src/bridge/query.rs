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

pub(crate) use cond::{escape_like, to_qv};
pub use types::QueryLimits;
pub(crate) use verb::{build_sql, lookup, op_db_query_build, op_db_query_sql, value_to_json};

#[cfg(test)]
#[path = "query_tests.rs"]
mod tests;
