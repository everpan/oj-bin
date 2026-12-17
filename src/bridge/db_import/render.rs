use serde_json::Value;

use super::super::db::Dialect;
use super::super::db_ddl::quote_ident;

/// 一批渲染产物：可执行 SQL + 序对齐的绑定参数。
#[derive(Debug, Clone, PartialEq)]
pub struct BatchSql {
    pub sql: String,
    pub params: Vec<Value>,
}

/// 导入模式：Append 纯插 / Upsert 按冲突键幂等 / Replace 整表替换
/// （delete + append 两段，T6 单事务内执行 render_delete + 各批）。
#[derive(Debug, Clone, PartialEq)]
pub enum ImportMode {
    Append,
    Upsert { conflict_keys: Vec<String> },
    Replace,
}

/// 绑定参数上限收敛（PG/MySQL 同 65535）：按 `65535/列数` 收敛批行数，
/// 不报错、参数序正确（Review Focus 4）。`cap` = 剩余行数（末批不空跑）。
/// 批行数三向收敛：cap（剩余行数）× batch_size × 方言变量上限/列数。
/// sqlite 变量上限 32766（SQLITE_MAX_VARIABLE_NUMBER ≥3.32 默认），低于
/// PG/MySQL 的 65535——宽表默认批在其上必然炸（review Important 实锤）。
pub fn batch_rows(dialect: Dialect, cap: usize, batch_size: usize, ncols: usize) -> usize {
    let max_vars = if dialect == Dialect::Sqlite {
        32766
    } else {
        65535
    };
    let per_stmt = (max_vars / ncols.max(1)).max(1);
    cap.min(batch_size).min(per_stmt)
}

/// Replace 模式的删旧段（T6 在单事务内先执行本句再逐批 insert）。
/// 标识符经 quote_ident；DELETE 无条件——整表语义即 spec §3 replace 定义。
pub fn render_delete(dialect: Dialect, table: &str) -> Result<String, String> {
    Ok(format!("DELETE FROM {}", quote_ident(dialect, table)?))
}

/// 渲染一批多值 INSERT。标识符安全由调用方的 `has_column` 白名单保证，本层仍
/// 经 `quote_ident` 引号包裹（纵深防御）；值为纯绑定参数，永不进 SQL 文本。
pub fn render_batch(
    dialect: Dialect,
    table: &str,
    columns: &[String],
    rows: &[Vec<Value>],
    mode: &ImportMode,
    table_pk: &[String],
) -> Result<BatchSql, String> {
    if rows.is_empty() {
        return Err("db import: render_batch with no rows".into());
    }
    let ncols = columns.len();
    for r in rows {
        if r.len() != ncols {
            return Err(format!(
                "db import: row has {} values but {} columns declared",
                r.len(),
                ncols
            ));
        }
    }
    match mode {
        ImportMode::Append => sea_insert(dialect, table, columns, rows),
        ImportMode::Replace => {
            Err("db import: replace mode renders via render_delete + append batches".into())
        }
        ImportMode::Upsert { conflict_keys } => {
            if conflict_keys.is_empty() {
                return Err("db import: upsert requires at least one conflict key".into());
            }
            for k in conflict_keys {
                if !columns.iter().any(|c| c == k) {
                    return Err(format!(
                        "db import: conflict key '{k}' not in import columns"
                    ));
                }
            }
            match dialect {
                Dialect::Postgres => {
                    let mut b = sea_insert(dialect, table, columns, rows)?;
                    b.sql.push_str(&pg_on_conflict(conflict_keys, columns)?);
                    Ok(b)
                }
                Dialect::MySql => {
                    if table_pk.is_empty() {
                        return Err(format!(
                            "db import: upsert on mysql requires a unique key (primary key) on table '{table}'"
                        ));
                    }
                    let mut b = sea_insert(dialect, table, columns, rows)?;
                    if let Some(suffix) = mysql_on_dup(conflict_keys, columns)? {
                        b.sql.push_str(&suffix);
                    }
                    Ok(b)
                }
                Dialect::Sqlite => {
                    if conflict_keys.len() != 1 || conflict_keys[0] != "rowid" {
                        return Err(
                            "db import: sqlite upsert only supports conflictKeys [\"rowid\"]"
                                .into(),
                        );
                    }
                    sqlite_or_replace(table, columns, rows)
                }
            }
        }
    }
}

/// sea-query 多值 INSERT 主干（append / PG·MySQL upsert 共用），
/// 渲染 + 参数提取全复用 query.rs 既有对（build_sql / value_to_json / to_qv）。
fn sea_insert(
    dialect: Dialect,
    table: &str,
    columns: &[String],
    rows: &[Vec<Value>],
) -> Result<BatchSql, String> {
    use sea_query::{Alias, Expr, Query};
    let mut ins = Query::insert();
    ins.into_table(Alias::new(table));
    ins.columns(columns.iter().map(Alias::new));
    for row in rows {
        let vals: Vec<Expr> = row
            .iter()
            .map(|v| Expr::val(super::super::query::to_qv(v)))
            .collect();
        ins.values(vals).map_err(|e| format!("db import: {e}"))?;
    }
    let (sql, vals) = super::super::query::build_sql(dialect, &ins);
    let mut params = Vec::with_capacity(vals.iter().count());
    for v in vals.iter() {
        params.push(super::super::query::value_to_json(v).map_err(|e| format!("db import: {e}"))?);
    }
    Ok(BatchSql { sql, params })
}

/// PG upsert 尾缀：`ON CONFLICT ("k",…) DO UPDATE SET "c" = "excluded"."c", …`
/// （SET 只含非 key 列；全是 key → DO NOTHING）。纯标识符 + 常量文本。
/// PG upsert 尾缀（修正案①：直挂多值 INSERT，不建临时表）。
/// 标识符经 quote_ident——Err 落 Err（未登记表的列/键是用户串，须防 panic）。
fn pg_on_conflict(keys: &[String], columns: &[String]) -> Result<String, String> {
    let ks = keys
        .iter()
        .map(|k| quote_ident(Dialect::Postgres, k))
        .collect::<Result<Vec<_>, _>>()?
        .join(", ");
    let sets: Vec<String> = columns
        .iter()
        .filter(|c| !keys.contains(c))
        .map(|c| -> Result<String, String> {
            let q = quote_ident(Dialect::Postgres, c)?;
            Ok(format!("{q} = \"excluded\".{q}"))
        })
        .collect::<Result<_, _>>()?;
    if sets.is_empty() {
        Ok(format!(" ON CONFLICT ({ks}) DO NOTHING"))
    } else {
        Ok(format!(
            " ON CONFLICT ({ks}) DO UPDATE SET {}",
            sets.join(", ")
        ))
    }
}

/// MySQL upsert 尾缀：`ON DUPLICATE KEY UPDATE `c` = VALUES(`c`), …`。
/// 非 key 列为空（全列皆 key）→ Ok(None)（无后缀：重复键时由方言报错 surfaced）。
fn mysql_on_dup(keys: &[String], columns: &[String]) -> Result<Option<String>, String> {
    let sets: Vec<String> = columns
        .iter()
        .filter(|c| !keys.contains(c))
        .map(|c| -> Result<String, String> {
            let q = quote_ident(Dialect::MySql, c)?;
            Ok(format!("{q} = VALUES({q})"))
        })
        .collect::<Result<_, _>>()?;
    if sets.is_empty() {
        Ok(None)
    } else {
        Ok(Some(format!(
            " ON DUPLICATE KEY UPDATE {}",
            sets.join(", ")
        )))
    }
}

/// sqlite upsert 特例（spec §4.3）：仅 rowid 键——sea-query 表达不了
/// `INSERT OR REPLACE`，整句手渲染；`?` 占位 + quote_ident，参数为行展平。
fn sqlite_or_replace(
    table: &str,
    columns: &[String],
    rows: &[Vec<Value>],
) -> Result<BatchSql, String> {
    let t = quote_ident(Dialect::Sqlite, table)?;
    let cols = columns
        .iter()
        .map(|c| quote_ident(Dialect::Sqlite, c))
        .collect::<Result<Vec<_>, _>>()?
        .join(", ");
    let one = format!("({})", vec!["?"; columns.len()].join(","));
    let body = vec![one; rows.len()].join(",");
    let params: Vec<Value> = rows.iter().flatten().cloned().collect();
    Ok(BatchSql {
        sql: format!("INSERT OR REPLACE INTO {t} ({cols}) VALUES {body}"),
        params,
    })
}
