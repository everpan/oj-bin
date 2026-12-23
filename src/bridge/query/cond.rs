use std::collections::HashMap;

use deno_error::JsErrorBox;
pub(super) use sea_query::{Alias, Expr, ExprTrait, LikeExpr, SimpleExpr, Value as Qv};
use serde_json::Value;

use super::super::db::Dialect;
use super::super::registry::TableDef;

use super::select::*;
use super::types::*;
use super::verb::*;

/// `max_limit` 的绝对上界（配置可上调但不能无界；装配期校验）。
pub const LIMIT_HARD_CAP: u32 = 100_000;

pub(crate) fn to_qv(v: &Value) -> Qv {
    // 大整数标记（v0.1.22 `$oj$i64` / v0.1.24 `$oj$u64`，`toBigInt()` / `toUBigInt()` 的返回值）：
    // 必须在 `other => to_string()` 之前——否则标记对象会被串化成文本（PG 拒绝 text → bigint）。
    if let Some(i) = oj_plugin_ffi::jsint::marker_i64(v) {
        return Qv::BigInt(Some(i));
    }
    if let Some(u) = oj_plugin_ffi::jsint::marker_u64(v) {
        return Qv::BigUnsigned(Some(u));
    }
    match v {
        Value::Null => Qv::String(None),
        Value::Bool(b) => Qv::Bool(Some(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Qv::BigInt(Some(i))
            } else if let Some(f) = n.as_f64() {
                Qv::Double(Some(f))
            } else {
                Qv::String(None)
            }
        }
        Value::String(s) => Qv::from(s.clone()),
        other => Qv::from(other.to_string()),
    }
}

/// op 的能力分类（v0.1.81）：决定一个 op 能出现在哪些语境。
/// - `Compare`：`col <op> <value>`，右操作数是调用方给的字面值。
/// - `Pattern`：`col LIKE <pattern>`，pattern 由值派生（`contains` 等），
///   值的 `%` / `_` 已被转义成字面量。
/// - `Nullary`：无右操作数（`isnull`）。
///
/// 单一职责：分类只回答「这个 op 是什么形态」，编译谓词由 `Op::apply` 负责。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OpClass {
    Compare,
    Pattern,
    Nullary,
}

/// LIKE 默认转义符。
pub(super) const LIKE_ESCAPE: char = '\\';

/// 把值里的 LIKE 元字符（`%` / `_` / 转义符自身）转成字面量。
/// 顺序要紧：先处理转义符本身，否则 `a\b` 会漏掉反斜杠的元语义。
pub(crate) fn escape_like(s: &str, esc: char) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if c == esc || c == '%' || c == '_' {
            out.push(esc);
        }
        out.push(c);
    }
    out
}

/// 字面量列的三方言形态（v0.1.81）：值一律绑定参数，差异只在要不要套 CAST。
/// - sqlite：裸 `?` 可用（`SELECT ? AS x` 合法），不套。
/// - mysql：`CAST(? AS CHAR)`——裸参数的列类型由驱动推断，与 UNION / 字符串比较
///   混用时类型不可靠，套一层统一成 CHAR。
/// - postgres：**必须** `CAST($1 AS TEXT)`——裸参数会报
///   `could not determine data type of parameter $1`。
///
/// 字面列能承载的值形态（v0.1.81）：标量，或大整数标记对象（`toBigInt()` 的产物，
/// 它本身就是标量的载体）。对象/数组一律不算 —— 它们会被串成 `{"a":1}` 这种文本。
pub(super) fn lit_is_scalar(v: &Value) -> bool {
    v.is_null()
        || matches!(v, Value::String(_) | Value::Bool(_) | Value::Number(_))
        || oj_plugin_ffi::jsint::marker_i64(v).is_some()
        || oj_plugin_ffi::jsint::marker_u64(v).is_some()
}

/// 类型名按裸标识符传入（不是 `Alias`）：`Alias` 会被渲染成 `"CHAR"` 而变成列名。
///
/// `insert_src`（v0.1.128）：select 是 INSERT 的**直接源**时为 true——pg 的
/// INSERT 目标列提供参数类型推断上下文，裸 `$n` 可推断（bigint/text 混合也成立，
/// 真机 PREPARE 验证）；独立 SELECT 里 pg 裸参数报
/// `could not determine data type of parameter $1`，必须保持 CAST。lit 只出现在
/// select 列清单（`ColSpec::Lit` 仅此一处），直接源的顶层列必有目标列上下文；
/// 嵌套子查询由调用点传 false 保持 CAST（推断只覆盖直接源顶层列清单）。
pub(super) fn lit_expr(v: &Value, dialect: Dialect, insert_src: bool) -> SimpleExpr {
    let e = Expr::val(to_qv(v));
    match dialect {
        Dialect::Sqlite => e,
        Dialect::MySql => e.cast_as("CHAR"),
        Dialect::Postgres if insert_src => e,
        Dialect::Postgres => e.cast_as("TEXT"),
    }
}

/// `col LIKE <pattern> ESCAPE <esc>`：pattern 与转义符都是**绑定参数**，
/// 不落进 SQL 文本（否则 `%` / `'` 就是拼接注入面）。
///
/// 嵌套方向要紧：ESCAPE 必须是 LIKE 的**右**操作数
/// （`Binary(col, Like, Binary(pattern, Escape, esc))`）。反过来的
/// `Binary(Binary(col, Like, pattern), Escape, esc)` 会被 sea-query 的括号化渲染成
/// `(col LIKE ?) ESCAPE ?` —— 语法错误。
pub(super) fn like_pred<T: ExprTrait>(t: T, pattern: &str, esc: char) -> SimpleExpr {
    let rhs = Expr::val(pattern.to_string())
        .binary(sea_query::BinOper::Escape, Expr::val(esc.to_string()));
    t.binary(sea_query::BinOper::Like, rhs)
}

impl Op {
    /// 该 op 的线上名字（`{op: "<name>"}` 里写的那个），报错文案用它。
    pub(super) fn name(self) -> &'static str {
        match self {
            Op::Eq => "eq",
            Op::Ne => "ne",
            Op::Gt => "gt",
            Op::Gte => "gte",
            Op::Lt => "lt",
            Op::Lte => "lte",
            Op::In => "in",
            Op::Like => "like",
            Op::IsNull => "isnull",
            Op::Contains => "contains",
            Op::StartsWith => "startswith",
            Op::EndsWith => "endswith",
        }
    }

    pub(super) fn class(self) -> OpClass {
        match self {
            Op::Eq | Op::Ne | Op::Gt | Op::Gte | Op::Lt | Op::Lte | Op::In | Op::Like => {
                OpClass::Compare
            }
            Op::Contains | Op::StartsWith | Op::EndsWith => OpClass::Pattern,
            Op::IsNull => OpClass::Nullary,
        }
    }

    /// 比较类 op 编译为谓词（`col <op> <value>`），值必填。
    /// 只服务 join ON 语境（那里没有 `escape` 字段，一律用默认转义符）。
    pub(super) fn apply<T: ExprTrait>(self, t: T, val: &Value) -> Result<SimpleExpr, JsErrorBox> {
        let esc = LIKE_ESCAPE;
        Ok(match (self, val) {
            (Op::Eq, v) => t.eq(Expr::val(to_qv(v))),
            (Op::Ne, v) => t.ne(Expr::val(to_qv(v))),
            (Op::Gt, v) => t.gt(Expr::val(to_qv(v))),
            (Op::Gte, v) => t.gte(Expr::val(to_qv(v))),
            (Op::Lt, v) => t.lt(Expr::val(to_qv(v))),
            (Op::Lte, v) => t.lte(Expr::val(to_qv(v))),
            (Op::In, Value::Array(a)) => {
                if a.is_empty() {
                    return Err(JsErrorBox::generic("in needs non-empty array"));
                }
                t.is_in(a.iter().map(|v| Expr::val(to_qv(v))))
            }
            (Op::In, _) => {
                return Err(JsErrorBox::generic("in needs array value"));
            }
            (Op::Like, v) => like_pred(t, &text_of(v), esc),
            // 其余（pattern / nullary 类）由调用方按 `class()` 提前挡掉。
            other => {
                return Err(JsErrorBox::generic(format!(
                    "op '{}' is not supported here",
                    other.0.name()
                )));
            }
        })
    }
}

/// 取 LIKE 转义符：缺省 `\`；给了就必须是**单个**字符（多字符会被静默截断成第一个，
/// 宁可报错）。
pub(super) fn escape_char_of(c: &Cond) -> Result<char, JsErrorBox> {
    match &c.escape {
        None => Ok(LIKE_ESCAPE),
        Some(s) => {
            let mut it = s.chars();
            match (it.next(), it.next()) {
                (Some(ch), None) => Ok(ch),
                _ => Err(JsErrorBox::generic(format!(
                    "escape must be a single char, got '{}'",
                    s
                ))),
            }
        }
    }
}

/// op 编译为谓词表达式（泛化：左操作数可为任意 ExprTrait——having 别名展开复用）。
/// `value` 为 None 时按 op 分派：eq/ne 取 NULL 右值、isnull 无值，其余报「needs value」。
pub(super) fn apply_op<T: ExprTrait>(t: T, c: &Cond) -> Result<SimpleExpr, JsErrorBox> {
    let val = &c.value;
    let rhs = |v: &Value| Expr::val(to_qv(v));
    let esc = escape_char_of(c)?;
    Ok(match c.op {
        Op::Eq => t.eq(rhs(val.as_ref().unwrap_or(&Value::Null))),
        Op::Ne => t.ne(rhs(val.as_ref().unwrap_or(&Value::Null))),
        Op::Gt => t.gt(rhs(val
            .as_ref()
            .ok_or_else(|| JsErrorBox::generic("gt needs value"))?)),
        Op::Gte => t.gte(rhs(val
            .as_ref()
            .ok_or_else(|| JsErrorBox::generic("gte needs value"))?)),
        Op::Lt => t.lt(rhs(val
            .as_ref()
            .ok_or_else(|| JsErrorBox::generic("lt needs value"))?)),
        Op::Lte => t.lte(rhs(val
            .as_ref()
            .ok_or_else(|| JsErrorBox::generic("lte needs value"))?)),
        Op::In => {
            let arr = val
                .as_ref()
                .and_then(|v| v.as_array())
                .ok_or_else(|| JsErrorBox::generic("in needs array value"))?;
            // 空集会被 sea-query 渲染成恒假（`IN ()` / `IN (NULL)`），
            // 结果是**静默 0 行**——与「查到 0 条」无法区分，故显式拒绝（v0.1.81）。
            if arr.is_empty() {
                return Err(JsErrorBox::generic("in needs non-empty array"));
            }
            let vals: Vec<Expr> = arr.iter().map(rhs).collect();
            t.is_in(vals)
        }
        Op::Like => {
            let v = val
                .as_ref()
                .ok_or_else(|| JsErrorBox::generic("like needs value"))?;
            // 裸 like：pattern 由用户给，`escape` 给了才挂 ESCAPE 子句。
            let pat = text_of(v);
            match &c.escape {
                Some(_) => like_pred(t, &pat, esc),
                None => t.like(LikeExpr::new(pat)),
            }
        }
        // 语义化模糊 op：pattern 由值派生，值里的 % / _ 一律当字面量。
        Op::Contains | Op::StartsWith | Op::EndsWith => {
            let v = val
                .as_ref()
                .ok_or_else(|| JsErrorBox::generic(format!("{} needs value", c.op.name())))?;
            let core = escape_like(&text_of(v), esc);
            let pat = match c.op {
                Op::Contains => format!("%{core}%"),
                Op::StartsWith => format!("{core}%"),
                _ => format!("%{core}"),
            };
            like_pred(t, &pat, esc)
        }
        Op::IsNull => t.is_null(),
    })
}

/// Cond 值的文本形态（数值/布尔等非字符串按 JSON 文本，与既有行为一致）。
pub(super) fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// 表来源：真实表（registry）或 CTE 虚拟表（声明列）。
pub(super) enum TableSrc<'a> {
    Real(&'a TableDef),
    Cte(&'a [String]),
}

impl TableSrc<'_> {
    pub(super) fn has_column(&self, col: &str) -> bool {
        match self {
            TableSrc::Real(t) => t.has_column(col),
            TableSrc::Cte(cols) => cols.iter().any(|c| c == col),
        }
    }

    /// 真实表按注册表类型判定；CTE 列无类型信息，声明即可排序。
    pub(super) fn is_sortable(&self, col: &str) -> bool {
        match self {
            TableSrc::Real(t) => t.is_sortable(col),
            TableSrc::Cte(cols) => cols.iter().any(|c| c == col),
        }
    }

    /// 全列名（select 省略 columns 时的展开清单）。
    pub(super) fn col_names(&self) -> Vec<&str> {
        match self {
            TableSrc::Real(t) => t.columns.keys().map(|s| s.as_str()).collect(),
            TableSrc::Cte(cols) => cols.iter().map(|s| s.as_str()).collect(),
        }
    }
}

/// 限定列解析上下文（select/where/orderBy/groupBy/having/join on 六处共用）。
pub(super) struct ColCtx<'a> {
    pub(super) base_name: &'a str,
    pub(super) base: TableSrc<'a>,
    pub(super) joins: Vec<(&'a str, TableSrc<'a>)>,
    /// 顶层 with 声明（未参与 FROM 的直接引用也可解析列——由 SQL 侧报错兜底）。
    pub(super) ctes: Vec<(&'a str, TableSrc<'a>)>,
}

impl ColCtx<'_> {
    /// 列引用 → 所属表来源：`"t.col"` 表段 ∈ {基表} ∪ {join 表} ∪ {CTE 名}，
    /// 列段对该来源校验；非限定仅解析基表（不查 join 表——天然拒绝歧义，强制全限定名）。
    pub(super) fn table_of(&self, col: &str, site: &str) -> Result<&TableSrc<'_>, JsErrorBox> {
        match col.split_once('.') {
            Some((t, c)) => {
                let ts = if t == self.base_name {
                    &self.base
                } else if let Some((_, ts)) = self.joins.iter().find(|(n, _)| *n == t) {
                    ts
                } else if let Some((_, ts)) = self.ctes.iter().find(|(n, _)| *n == t) {
                    ts
                } else {
                    return Err(JsErrorBox::generic(format!(
                        "unknown table '{t}' in {site}"
                    )));
                };
                if !ts.has_column(c) {
                    return Err(JsErrorBox::generic(format!(
                        "unknown column '{col}' in {site}"
                    )));
                }
                Ok(ts)
            }
            None if self.base.has_column(col) => Ok(&self.base),
            None => Err(JsErrorBox::generic(format!(
                "unknown column '{col}' in {site}"
            ))),
        }
    }

    pub(super) fn check_col(&self, col: &str, site: &str) -> Result<(), JsErrorBox> {
        self.table_of(col, site).map(|_| ())
    }
}

/// 列引用 → ColumnRef（qualified → (table, col) 元组；join on 的列对列等值也用它）。
pub(super) fn col_ref(col: &str) -> sea_query::ColumnRef {
    match col.split_once('.') {
        Some((t, c)) => (Alias::new(t), Alias::new(c)).into(),
        None => Alias::new(col).into(),
    }
}

/// 列引用 → 列表达式。
/// 注：sea-query 1.0 起 `SimpleExpr` 即 `Expr` 的类型别名，无需转换。
pub(super) fn col_simple_expr(col: &str) -> SimpleExpr {
    Expr::col(col_ref(col))
}

pub(super) const COND_LEAF_MAX: usize = 64;

/// 单个 CASE 列的 when 子句上限。
pub(super) const CASE_WHEN_MAX: usize = 16;

/// 嵌套 select 通用约束（site 用于报错定位：subquery/exists/union/cte）。
/// with 的禁带判断由 Task 18 落地字段后补上（unions 已落地）。
pub(super) fn validate_nested(req: &QueryReq, depth: u8, site: &str) -> Result<(), JsErrorBox> {
    if depth >= REQ_NEST_MAX {
        return Err(JsErrorBox::generic(format!(
            "{site}: nested select too deep"
        )));
    }
    if req.verb != Verb::Select {
        return Err(JsErrorBox::generic(format!(
            "{site}: nested select must be select"
        )));
    }
    if !req.unions.is_empty() || !req.with.is_empty() {
        return Err(JsErrorBox::generic(format!(
            "{site}: nested select does not accept with/unions (v1)"
        )));
    }
    // 嵌套无隐式 LIMIT 兜底（Task 16 起），offset 无 limit 会渲染裸 OFFSET——
    // 嵌套分页本无意义，要求成对出现，把 DB 语法错提前为校验错（F-2）。
    if req.limit.is_none() && req.offset.is_some() {
        return Err(JsErrorBox::generic(format!(
            "{site}: nested select offset requires limit"
        )));
    }
    Ok(())
}

/// 叶子内的子查询编译（where/having 叶子共用）：无 subquery → None。
/// op ∈ in/eq/ne/gt/gte/lt/lte；value 与 subquery 互斥；isnull/like 不接受。
pub(super) fn leaf_subquery(
    c: &Cond,
    ctx: &ColCtx<'_>,
    bx: Build<'_>,
    sel_depth: u8,
    site: &str,
) -> Result<Option<SimpleExpr>, JsErrorBox> {
    let Some(sub) = c.subquery.as_deref() else {
        return Ok(None);
    };
    // 按 class 判定而不是逐个点名（v0.1.81）：pattern 类（contains 等）与
    // nullary 类（isnull）形态上就构不成 `col <op> (SELECT ...)`，
    // 新增 op 只要分好类就自动落进这条守卫，不必再改这里。
    match c.op.class() {
        OpClass::Pattern | OpClass::Nullary => {
            return Err(JsErrorBox::generic(format!(
                "{} does not accept subquery",
                c.op.name()
            )));
        }
        OpClass::Compare => {}
    }
    if c.op == Op::Like {
        return Err(JsErrorBox::generic("like does not accept subquery"));
    }
    if c.value.is_some() {
        return Err(JsErrorBox::generic(
            "value and subquery are mutually exclusive",
        ));
    }
    validate_nested(sub, sel_depth + 1, "subquery")?;
    ctx.check_col(&c.field, site)?;
    let col = col_simple_expr(&c.field);
    let sel = build_select_stmt(sub, bx, sel_depth + 1, false)?;
    // ExprTrait 的 eq/ne/gt/gte/lt/lte 接受 R: Into<Expr>（SelectStatement 可转）；
    // in 走 in_subquery——比较 op 渲染为 `col = (SELECT ...)` 标量子查询。
    Ok(Some(match c.op {
        Op::In => Expr::expr(col).in_subquery(sel),
        Op::Eq => Expr::expr(col).eq(sel),
        Op::Ne => Expr::expr(col).ne(sel),
        Op::Gt => Expr::expr(col).gt(sel),
        Op::Gte => Expr::expr(col).gte(sel),
        Op::Lt => Expr::expr(col).lt(sel),
        Op::Lte => Expr::expr(col).lte(sel),
        Op::Like | Op::IsNull | Op::Contains | Op::StartsWith | Op::EndsWith => {
            unreachable!("rejected above")
        }
    }))
}

/// 条件树 → SimpleExpr（树形递归一份，叶子解析由 site 注入；exists 臂由调用方注入——
/// 子查询编译需要 reg/嵌套层数，闭包捕获而非泛化参数）。
pub(super) fn cond_expr_generic(
    t: &CondTree,
    leaf: &mut dyn FnMut(&Cond) -> Result<SimpleExpr, JsErrorBox>,
    exists: &mut dyn FnMut(&QueryReq) -> Result<SimpleExpr, JsErrorBox>,
    depth: usize,
    leaves: &mut usize,
) -> Result<SimpleExpr, JsErrorBox> {
    if depth > COND_DEPTH_MAX {
        return Err(JsErrorBox::generic("condition tree too deep (max 8)"));
    }
    match t {
        CondTree::Leaf(c) => {
            *leaves += 1;
            if *leaves > COND_LEAF_MAX {
                return Err(JsErrorBox::generic(
                    "condition tree too large (max 64 leaves)",
                ));
            }
            leaf(c)
        }
        CondTree::Exists(sub) => {
            *leaves += 1;
            if *leaves > COND_LEAF_MAX {
                return Err(JsErrorBox::generic(
                    "condition tree too large (max 64 leaves)",
                ));
            }
            exists(sub)
        }
        CondTree::And(xs) | CondTree::Or(xs) => {
            let mut cond = if matches!(t, CondTree::And(_)) {
                sea_query::Condition::all()
            } else {
                sea_query::Condition::any()
            };
            for x in xs {
                cond = cond.add(cond_expr_generic(x, leaf, exists, depth + 1, leaves)?);
            }
            Ok(SimpleExpr::from(cond))
        }
        CondTree::Not(x) => {
            let mut cond = sea_query::Condition::all();
            cond = cond.add(cond_expr_generic(x, leaf, exists, depth + 1, leaves)?);
            Ok(SimpleExpr::from(cond.not()))
        }
    }
}

/// 条件树 → SimpleExpr（where 叶子：白名单列，限定列经 ColCtx 支持联表；
/// sel_depth 为嵌套 select 层数，随子查询/exists 递归 +1）。
pub(super) fn cond_expr(
    t: &CondTree,
    ctx: &ColCtx<'_>,
    bx: Build<'_>,
    sel_depth: u8,
    depth: usize,
    leaves: &mut usize,
) -> Result<SimpleExpr, JsErrorBox> {
    cond_expr_generic(
        t,
        &mut |c| {
            if let Some(e) = leaf_subquery(c, ctx, bx, sel_depth, "where")? {
                return Ok(e);
            }
            ctx.check_col(&c.field, "where")?;
            apply_op(col_simple_expr(&c.field), c)
        },
        &mut |sub| {
            validate_nested(sub, sel_depth + 1, "exists")?;
            Ok(Expr::exists(build_select_stmt(
                sub,
                bx,
                sel_depth + 1,
                false,
            )?))
        },
        depth,
        leaves,
    )
}

/// 条件树 → SimpleExpr（having 叶子：白名单列优先，未命中查聚合别名台账展开——
/// PG 不允许 HAVING 引用 select 输出别名，展开消灭方言分叉；subquery/exists 同 where）。
pub(super) fn cond_expr_having(
    t: &CondTree,
    ctx: &ColCtx<'_>,
    aliases: &HashMap<String, SimpleExpr>,
    bx: Build<'_>,
    sel_depth: u8,
    depth: usize,
    leaves: &mut usize,
) -> Result<SimpleExpr, JsErrorBox> {
    cond_expr_generic(
        t,
        &mut |c| {
            if let Some(e) = leaf_subquery(c, ctx, bx, sel_depth, "having")? {
                return Ok(e);
            }
            if ctx.check_col(&c.field, "having").is_ok() {
                apply_op(col_simple_expr(&c.field), c)
            } else {
                let e = aliases.get(&c.field).ok_or_else(|| {
                    JsErrorBox::generic(format!("unknown column '{}' in having", c.field))
                })?;
                apply_op(Expr::expr(e.clone()), c)
            }
        },
        &mut |sub| {
            validate_nested(sub, sel_depth + 1, "exists")?;
            Ok(Expr::exists(build_select_stmt(
                sub,
                bx,
                sel_depth + 1,
                false,
            )?))
        },
        depth,
        leaves,
    )
}

#[cfg(test)]
#[path = "cond_extra_tests.rs"]
mod extra_tests;
