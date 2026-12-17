use std::collections::HashMap;

use deno_error::JsErrorBox;
use sea_query::{
    Alias, Expr, ExprTrait, IntoColumnRef, Order, OverStatement, Query, SelectStatement, SimpleExpr,
};

use super::cond::*;
use super::types::*;
use super::verb::*;

/// 构造 select 语句（含 join/where/group/having/order/limit）；depth 为嵌套层数。
/// 顶层（depth=0）由 build_statement 调用后统一 build；嵌套层被子查询/exists 复用，
/// `insert_src`（v0.1.128）：本 select 是否是 INSERT 的**直接源**。仅顶层
/// INSERT 的 fromSelect 调用点传 true；所有嵌套边界（compare/exists 子查询、
/// union 成员、CTE 查询）传 false——pg 的目标列类型推断只覆盖直接源顶层列清单。
/// 不单独 build（参数由 sea-query 跨整棵语句树统一收集）。
pub(super) fn build_select_stmt(
    req: &QueryReq,
    bx: Build<'_>,
    depth: u8,
    insert_src: bool,
) -> Result<SelectStatement, JsErrorBox> {
    let ctx = resolve_select_ctx(req, bx)?;
    let mut q = Query::select();
    // 聚合别名台账（alias → 原表达式），having 展开用（Task 11）。
    let mut agg_aliases: HashMap<String, SimpleExpr> = HashMap::new();
    apply_select_columns(&mut q, req, &ctx, bx, depth, insert_src, &mut agg_aliases)?;
    if req.distinct {
        q.distinct();
    }
    apply_select_joins(&mut q, req, &ctx)?;
    apply_select_tail(&mut q, req, &ctx, bx, depth, &agg_aliases)?;
    Ok(q)
}

/// 解析基表与 join 表（CTE 名遮蔽同名真实表；自 join 未起别名 / 别名撞车 / 空 on 在此拒绝）。
fn resolve_select_ctx<'a>(req: &'a QueryReq, bx: Build<'a>) -> Result<ColCtx<'a>, JsErrorBox> {
    // CTE 虚拟表集合（本层 with 声明；嵌套层 validate_nested 已保证为空）。
    // WITH 名遮蔽同名真实表（SQL 语义）；CTE 名跳过 registry 解析。
    let cte_cols = |name: &str| {
        req.with
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.columns.as_slice())
    };
    let resolve = |name: &str| -> Result<TableSrc<'_>, JsErrorBox> {
        if let Some(cols) = cte_cols(name) {
            return Ok(TableSrc::Cte(cols));
        }
        Ok(TableSrc::Real(bx.reg.get(name).ok_or_else(|| {
            JsErrorBox::generic(format!("unknown table '{name}'"))
        })?))
    };
    let ctes: Vec<(&str, TableSrc<'_>)> = req
        .with
        .iter()
        .map(|c| (c.name.as_str(), TableSrc::Cte(c.columns.as_slice())))
        .collect();
    let base = resolve(&req.table.name)?;
    // join 表先行解析（自 join / 空 on / 未知表在此拒绝；join 表可为 CTE 名）。
    let mut join_defs: Vec<(&str, TableSrc<'_>)> = Vec::new();
    for j in &req.joins {
        // 判定改为按 **sql_name()**（v0.1.81）：两侧都指向同一张表但别名不同
        // → 放行（`a AS x` JOIN `a AS y`）；SQL 侧标识撞车（含都无别名）→ 仍拒。
        // 文案按成因分开：同真名是自 join 没起别名，异真名是别名撞车。
        if j.table.sql_name() == req.table.sql_name() {
            let msg = if j.table.name == req.table.name {
                format!(
                    "self join needs distinct table aliases (got '{}')",
                    j.table.sql_name()
                )
            } else {
                format!("duplicate table alias '{}'", j.table.sql_name())
            };
            return Err(JsErrorBox::generic(msg));
        }
        if j.on.is_empty() {
            return Err(JsErrorBox::generic(format!(
                "join '{}' needs non-empty on",
                j.table.name
            )));
        }
        join_defs.push((j.table.sql_name(), resolve(&j.table.name)?));
    }
    Ok(ColCtx {
        base_name: req.table.sql_name(),
        base,
        joins: join_defs,
        ctes,
    })
}

/// 投影列装配：全列 / 显式列 / 字面量 / 聚合（含 distinct）/ CASE / 窗口函数。
fn apply_select_columns(
    q: &mut SelectStatement,
    req: &QueryReq,
    ctx: &ColCtx<'_>,
    bx: Build<'_>,
    depth: u8,
    insert_src: bool,
    agg_aliases: &mut HashMap<String, SimpleExpr>,
) -> Result<(), JsErrorBox> {
    // `select(["*"])`：与「不写 select」同义（展开 registry 全列）。
    // 与显式列混用 / 与 join 混用一律拒绝——SQL 里的 `*` 在 join 下会把两表列
    // 全捞出来（同名 id 撞名），与「基表全列」不是一回事，宁可报错也不猜（v0.1.81）。
    let star = req.columns.iter().any(|c| matches!(c, ColSpec::Star));
    if star {
        if req.columns.len() != 1 {
            return Err(JsErrorBox::generic("select '*' must be the only column"));
        }
        if !req.joins.is_empty() {
            return Err(JsErrorBox::generic("select '*' is not allowed with joins"));
        }
    }
    let cols: &[ColSpec] = if star { &[] } else { req.columns.as_slice() };
    if cols.is_empty() {
        // 全列；带 join 时全部限定为基表列（两表同名列如 id 歧义）。
        let names = ctx.base.col_names();
        let cols: Vec<SimpleExpr> = if req.joins.is_empty() {
            names.iter().map(|c| col_simple_expr(c)).collect()
        } else {
            names
                .iter()
                .map(|c| col_simple_expr(&format!("{}.{c}", req.table.sql_name())))
                .collect()
        };
        q.exprs(cols);
    } else {
        // site 复刻既有报错文案形态 `unknown column '<c>' on '<table>'`（既有测试锁定）。
        let site = format!("on '{}'", req.table.sql_name());
        for spec in cols {
            match spec {
                ColSpec::Star => unreachable!("star is filtered out above"),
                ColSpec::Lit(l) => {
                    // 别名形状与其他列规格同一把尺子（注入面在 Alias::new 之外再挡一层）。
                    check_alias(&l.r#as)?;
                    // 值必须是标量：对象/数组会被 to_qv 串成 `{"a":1}` / `["x"]`
                    // 这种谁也没想写的文本 —— 大整数标记对象除外（它是标量的载体）。
                    if !lit_is_scalar(&l.lit) {
                        return Err(JsErrorBox::generic(format!(
                            "lit column '{}' needs a scalar value (string/number/bool/null)",
                            l.r#as
                        )));
                    }
                    q.expr_as(
                        lit_expr(&l.lit, bx.dialect, insert_src),
                        Alias::new(&l.r#as),
                    );
                }
                ColSpec::Name(c) => {
                    ctx.check_col(c, &site)?;
                    q.expr(col_simple_expr(c));
                }
                ColSpec::Agg(a) => {
                    let AggSpec {
                        r#fn,
                        field,
                        r#as,
                        distinct,
                    } = a;
                    // count(distinct col)（v0.1.82）：仅 count 支持 distinct，且必须有具名列
                    // （`COUNT(DISTINCT *)` 不是合法 SQL）。显式拒绝而非静默忽略——给了
                    // 不生效的键等于用户以为生效了。
                    if *distinct {
                        match (r#fn, field.as_deref()) {
                            (AggFn::Count, Some(f)) if f != "*" => {}
                            (AggFn::Count, _) => {
                                return Err(JsErrorBox::generic("count distinct needs a field"));
                            }
                            _ => {
                                return Err(JsErrorBox::generic(
                                    "distinct is only supported on count",
                                ));
                            }
                        }
                    }
                    let arg: SimpleExpr = match (r#fn, field.as_deref()) {
                        (AggFn::Count, None) | (AggFn::Count, Some("*")) => {
                            Expr::col(sea_query::Asterisk)
                        }
                        (_, None) => {
                            return Err(JsErrorBox::generic(
                                "aggregate needs field (only count allows omission)",
                            ));
                        }
                        (_, Some(f)) => {
                            ctx.check_col(f, &site)?;
                            col_simple_expr(f)
                        }
                    };
                    let e: SimpleExpr = match r#fn {
                        AggFn::Count if *distinct => sea_query::Func::count_distinct(arg),
                        AggFn::Count => sea_query::Func::count(arg),
                        AggFn::Sum => sea_query::Func::sum(arg),
                        AggFn::Avg => sea_query::Func::avg(arg),
                        AggFn::Min => sea_query::Func::min(arg),
                        AggFn::Max => sea_query::Func::max(arg),
                    }
                    .into();
                    if let Some(a) = r#as {
                        check_alias(a)?;
                        agg_aliases.insert(a.clone(), e.clone());
                        q.expr_as(e, Alias::new(a));
                    } else {
                        q.expr(e);
                    }
                }
                ColSpec::Case(c) => {
                    if c.case.when.is_empty() {
                        return Err(JsErrorBox::generic("case needs non-empty when"));
                    }
                    if c.case.when.len() > CASE_WHEN_MAX {
                        return Err(JsErrorBox::generic(format!(
                            "case when count exceeds {CASE_WHEN_MAX}"
                        )));
                    }
                    check_alias(&c.r#as)?;
                    let mut case = sea_query::CaseStatement::new();
                    // 所有 when 共享每棵条件树 64 叶预算（F-3：原每 when 独立预算）。
                    let mut leaves = 0usize;
                    for w in &c.case.when {
                        let e = cond_expr(&w.cond, ctx, bx, depth, 1, &mut leaves)?;
                        case = case.case(
                            sea_query::Condition::all().add(e),
                            Expr::val(to_qv(&w.then)),
                        );
                    }
                    if let Some(e) = &c.case.r#else {
                        case = case.finally(Expr::val(to_qv(e)));
                    }
                    q.expr_as(case, Alias::new(&c.r#as));
                }
                ColSpec::Window(w) => {
                    check_alias(&w.r#as)?;
                    let name = match w.window.r#fn {
                        WinFn::RowNumber => "ROW_NUMBER",
                        WinFn::Rank => "RANK",
                        WinFn::DenseRank => "DENSE_RANK",
                    };
                    let mut win = sea_query::WindowStatement::new();
                    for c in &w.window.partition_by {
                        ctx.check_col(c, "window partition_by")?;
                        win.add_partition_by(col_simple_expr(c));
                    }
                    for o in &w.window.order_by {
                        ctx.check_col(&o.field, "window order_by")?;
                        let dir = match o.dir.as_deref() {
                            Some("desc") => Order::Desc,
                            _ => Order::Asc,
                        };
                        win.order_by_columns([(Alias::new(&o.field), dir)]);
                    }
                    q.expr_window_as(
                        sea_query::Func::cust(Alias::new(name)),
                        win.take(),
                        Alias::new(&w.r#as),
                    );
                }
            }
        }
    }
    Ok(())
}

/// FROM 与 JOIN 装配（ON 列对/值条件 + 多租户防护注入）。
fn apply_select_joins(
    q: &mut SelectStatement,
    req: &QueryReq,
    ctx: &ColCtx<'_>,
) -> Result<(), JsErrorBox> {
    // FROM：有别名渲染 `t AS u`，否则逐字节保持现状（v0.1.81）。
    from_or_as(q, &req.table);
    for j in &req.joins {
        let mut on = sea_query::Condition::all();
        for p in &j.on {
            match p {
                OnPair::Cols { left, right } => {
                    ctx.check_col(left, "join on")?;
                    ctx.check_col(right, "join on")?;
                    on = on.add(col_simple_expr(left).equals(col_ref(right)));
                }
                // 值条件只收比较类 op（解析期已挡，见 `OnPair::deserialize`）。
                OnPair::Val { left, op, value } => {
                    ctx.check_col(left, "join on")?;
                    on = on.add(op.apply(col_simple_expr(left), value)?);
                }
            }
        }
        // 多租户防护注入（apply_tenant 填充）：join 表 tenant_id 进 ON 子句。
        // 限定前缀用 **sql_name()**（别名）——JOIN 已渲染成 `t AS u`，
        // 用真名会得到不存在的限定表 → SQL 报错（v0.1.81）。
        if let Some(tid) = &j.tenant_id {
            on = on.add(
                col_simple_expr(&format!("{}.tenant_id", j.table.sql_name()))
                    .eq(Expr::val(to_qv(tid))),
            );
        }
        let jt = match j.kind {
            JoinKind::Inner => sea_query::JoinType::InnerJoin,
            JoinKind::Left => sea_query::JoinType::LeftJoin,
        };
        join_or_as(q, jt, &j.table, on);
    }
    Ok(())
}

/// WHERE / GROUP BY / HAVING / ORDER BY / 分页 / UNION 臂装配。
fn apply_select_tail(
    q: &mut SelectStatement,
    req: &QueryReq,
    ctx: &ColCtx<'_>,
    bx: Build<'_>,
    depth: u8,
    agg_aliases: &HashMap<String, SimpleExpr>,
) -> Result<(), JsErrorBox> {
    let mut leaves = 0usize;
    for c in &req.conditions {
        q.and_where(cond_expr(c, ctx, bx, depth, 1, &mut leaves)?);
    }
    for g in &req.group_by {
        ctx.check_col(g, "groupBy")?;
    }
    if !req.group_by.is_empty() {
        q.group_by_columns(req.group_by.iter().map(|g| match g.split_once('.') {
            Some((t, c)) => (Alias::new(t), Alias::new(c)).into_column_ref(),
            None => Alias::new(g).into_column_ref(),
        }));
    }
    if let Some(h) = &req.having {
        let mut leaves = 0;
        let e = cond_expr_having(h, ctx, agg_aliases, bx, depth, 1, &mut leaves)?;
        let mut cond = sea_query::Condition::all();
        cond = cond.add(e);
        q.cond_having(cond);
    }
    for o in &req.order_by {
        let td = ctx.table_of(&o.field, "orderBy")?;
        let bare = o.field.rsplit('.').next().unwrap_or(&o.field);
        if !td.is_sortable(bare) {
            return Err(JsErrorBox::generic(format!(
                "column '{}' not sortable",
                o.field
            )));
        }
        let dir = match o.dir.as_deref() {
            Some("desc") => Order::Desc,
            _ => Order::Asc,
        };
        q.order_by_expr(col_simple_expr(&o.field), dir);
    }
    // v0.1.20：limit 已在 op 层归一化（显式 clamp 到 max、顶层未给则补 default），
    // 构造器只按给定值渲染 —— 嵌套子查询/union 成员的 limit 仍为 None ⇒ 不隐式截断
    // （union 成员括号内禁 LIMIT：SQLite 复合项语法）。
    if let Some(l) = req.limit {
        q.limit(l as u64);
    }
    if let Some(off) = req.offset {
        q.offset(off as u64);
    }
    // union 臂：基查询与成员都须显式列、列数一致；成员禁排序/分页；
    // 嵌套约束（深度/动词/禁 unions）过 validate_nested，成员复用本函数构造。
    if !req.unions.is_empty() {
        if req.columns.is_empty() {
            return Err(JsErrorBox::generic("union requires explicit columns"));
        }
        for arm in &req.unions {
            validate_nested(&arm.query, depth + 1, "union")?;
            let m = &arm.query;
            if m.columns.is_empty() {
                return Err(JsErrorBox::generic("union requires explicit columns"));
            }
            if m.columns.len() != req.columns.len() {
                return Err(JsErrorBox::generic(format!(
                    "union column count mismatch: {} vs {}",
                    req.columns.len(),
                    m.columns.len()
                )));
            }
            if !m.order_by.is_empty() || m.limit.is_some() || m.offset.is_some() {
                return Err(JsErrorBox::generic(
                    "union member does not accept order_by/limit/offset",
                ));
            }
            let member = build_select_stmt(m, bx, depth + 1, false)?;
            let ty = match arm.kind {
                UnionKind::All => sea_query::UnionType::All,
                UnionKind::Distinct => sea_query::UnionType::Distinct,
            };
            q.union(ty, member);
        }
    }
    Ok(())
}

/// 顶层 WITH 装配（build_select_stmt 不做 with 判断——嵌套嵌入只需要 SelectStatement；
/// SelectStatement::with 消费 self 返回 WithQuery，由 build_statement 的 Select 臂包装）。
/// name/columns 过别名形状校验；成员过 validate_nested（禁 with/unions/非 select）。
pub(super) fn build_with_clause(
    req: &QueryReq,
    bx: Build<'_>,
    depth: u8,
) -> Result<sea_query::WithClause, JsErrorBox> {
    let mut clause = sea_query::WithClause::new();
    for c in &req.with {
        check_alias(&c.name)?;
        if c.columns.is_empty() {
            return Err(JsErrorBox::generic("cte needs non-empty columns"));
        }
        for col in &c.columns {
            check_alias(col)?;
        }
        validate_nested(&c.query, depth + 1, "cte")?;
        let mut cte = sea_query::CommonTableExpression::new();
        cte.table_name(Alias::new(&c.name));
        cte.columns(c.columns.iter().map(Alias::new));
        cte.query(build_select_stmt(&c.query, bx, depth + 1, false)?);
        clause.cte(cte);
    }
    Ok(clause)
}
